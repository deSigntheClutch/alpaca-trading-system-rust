#!/usr/bin/env python3
"""Independent re-implementation of the momentum_rotation and momentum_guard backtests,
for checking the engine.

What it is for
    The Rust backtester writes a run file (config, per-day equity/cash/positions/fills,
    metrics). This script re-simulates the same run from the raw daily bars, using only
    the written rules (engine rules E1-E7; momentum_rotation rules S1-S6; momentum_guard
    rules G1-G10), and compares every fill and every day's equity and cash against the
    engine's output. config.strategy picks the strategy; the engine part is shared.

momentum_guard (G1-G10), as implemented in MomentumGuard below
    G1  need = 253 if blend == 1 else lookback + skip + 1; the strategy sees each
        symbol's last max(need, trend_sma, regime_sma, 20) bars with ts <= today.
    G2  k = day_index - offset; k < 0 nothing. k % rebalance_days == 0: rebalance day.
        Else risk_days > 0 and k % risk_days == 0: signal-check day. equity <= 0: nothing.
    G3  eligible: last bar is today, >= need bars, window = last need bars spans
        <= (need - 1) * 1.6 + 10 days, consecutive close ratios in [0.5, 2.0], mean
        20-bar dollar volume >= min_dollar_volume_m * 1e6 (when > 0), finite strength.
    G4  blend 0: strength = window[lookback] / window[0] - 1, order by strength desc.
        blend 1: r_h = window[252] / window[252 - h] - 1 for h in 63/126/252; rank on
        each (1 = best), order by mean rank asc; strength = mean of the three r_h.
        Ties by symbol ascending everywhere.
    G5  risk-on: regime_sma == 0 or SPY (bar today, >= regime_sma bars) closes above
        its regime_sma mean. uptrend: trend_sma == 0 or >= trend_sma bars and last
        close above the trend_sma mean.
    G6  held = qty > 0 and seen; weight = qty * last seen close / equity.
    G7  rebalance, risk-on, per held (first match): no bar today -> kept; not
        eligible / not uptrend / strength <= 0 / rank > hold_rank -> exit; else kept.
    G8  signal check, risk-on, per held: no bar today -> kept; not uptrend -> exit.
        Risk-off on either kind of day: every held symbol to 0, no entries.
    G9  slots = top_n - kept; entries = first slots of the order, looking only at ranks
        <= hold_rank, that are not held, strength > 0 and uptrend.
    G10 weights as in momentum_rotation (kept keep current weight, scaled to budget;
        entries min(budget / top_n, free / entries)).
    For guard runs the script also prints how often each branch fired in its own
    simulation (risk-off days, exits by reason, refills at a signal check, scaled
    kept weights, entries capped by free cash).

Independence
    It deliberately shares no code with the Rust engine and was written without reading
    it. If the two disagree, that is a finding about one of them, not something to paper
    over here.

No look-ahead
    Decisions on day t use only bars with ts <= t. Whole bar files are loaded (the
    calendar and "does this file have a bar after t" need them), but nothing after the
    run's window_end is simulated or printed.

Usage
    python3 -I recompute_momentum_rotation.py --bars DIR --run RUN.json
Exit code 0 on a full match, 1 otherwise.
"""

import argparse
import bisect
import datetime as dt
import json
import math
import os
import sys
from collections import Counter

MS_PER_DAY = 86_400_000
QTY_REL_TOL = 1e-6
PRICE_REL_TOL = 1e-9
EQUITY_REL_TOL = 1e-6


# ---------------------------------------------------------------- helpers

def utc_date(ts_ms):
    return dt.datetime.fromtimestamp(ts_ms / 1000, tz=dt.timezone.utc).date()


def rel_err(a, b):
    scale = max(abs(a), abs(b))
    return 0.0 if scale == 0 else abs(a - b) / scale


def iso_week(ts_ms):
    year, week, _ = utc_date(ts_ms).isocalendar()
    return f"{year}-W{week:02d}"


class SymbolBars:
    """One symbol's bars, oldest first, with a ts index for bisect lookups."""

    def __init__(self, bars):
        self.bars = bars
        self.ts = [b["ts"] for b in bars]
        self.by_ts = {b["ts"]: b for b in bars}

    def bar_on(self, t):
        return self.by_ts.get(t)

    def count_upto(self, t):
        """Number of bars with ts <= t."""
        return bisect.bisect_right(self.ts, t)

    def last_k_upto(self, t, k):
        n = self.count_upto(t)
        return self.bars[max(0, n - k):n]

    def has_bar_after(self, t):
        return self.ts and self.ts[-1] > t


def load_bars(bars_dir, symbol):
    path = os.path.join(bars_dir, f"{symbol}.jsonl")
    if not os.path.exists(path):
        return None
    bars = []
    with open(path) as fh:
        for line in fh:
            line = line.strip()
            if line:
                bars.append(json.loads(line))
    bars.sort(key=lambda b: b["ts"])
    return SymbolBars(bars)


# ---------------------------------------------------------------- strategy (S1-S6)

class MomentumRotation:
    def __init__(self, params):
        self.lookback = int(params["lookback"])
        self.skip = int(params["skip"])
        self.top_n = int(params["top_n"])
        self.hold_rank = int(params["hold_rank"])
        self.rebalance_days = int(params["rebalance_days"])
        self.offset = int(params["offset"])
        self.regime_sma = int(params["regime_sma"])
        self.min_dollar_volume_m = float(params["min_dollar_volume_m"])
        self.need = self.lookback + self.skip + 1
        self.history_len = max(self.need, self.regime_sma, 20)

    def momentum_if_eligible(self, t, seen_bars):
        """S2: return momentum when the symbol is eligible on day t, else None."""
        if not seen_bars or seen_bars[-1]["ts"] != t:
            return None
        if len(seen_bars) < self.need:
            return None
        window = seen_bars[-self.need:]
        span_days = (t - window[0]["ts"]) / MS_PER_DAY
        if span_days > (self.lookback + self.skip) * 1.6 + 10:
            return None
        for prev, cur in zip(window, window[1:]):
            if prev["close"] <= 0:
                return None
            ratio = cur["close"] / prev["close"]
            if not (0.5 <= ratio <= 2.0):
                return None
        if self.min_dollar_volume_m > 0:
            last20 = seen_bars[-20:]
            mean_dv = sum(b["close"] * b["volume"] for b in last20) / len(last20)
            if mean_dv < self.min_dollar_volume_m * 1e6:
                return None
        base = window[0]["close"]
        if not base > 0:
            return None
        mom = window[self.lookback]["close"] / base - 1
        if not math.isfinite(mom):
            return None
        return mom

    def risk_on(self, t, seen):
        """S4."""
        if self.regime_sma == 0:
            return True
        spy = seen.get("SPY")
        if not spy or spy[-1]["ts"] != t or len(spy) < self.regime_sma:
            return False
        closes = [b["close"] for b in spy[-self.regime_sma:]]
        return spy[-1]["close"] > sum(closes) / len(closes)

    def targets(self, t, seen, positions, last_close, equity, day_index, max_gross):
        """Return {symbol: target weight}. Absent symbol = no opinion (no order)."""
        if day_index % self.rebalance_days != self.offset:
            return {}
        if equity <= 0:
            return {}

        held = sorted(s for s, q in positions.items() if q > 0 and s in seen)
        if not self.risk_on(t, seen):
            return {s: 0.0 for s in held}

        momentum = {}
        for sym, bars in seen.items():
            m = self.momentum_if_eligible(t, bars)
            if m is not None:
                momentum[sym] = m
        ranked = sorted(momentum, key=lambda s: (-momentum[s], s))
        rank = {s: i + 1 for i, s in enumerate(ranked)}

        budget = min(1.0, max_gross)
        targets = {}
        kept = {}
        for sym in held:
            has_bar_today = seen[sym][-1]["ts"] == t
            if not has_bar_today:
                kept[sym] = positions[sym] * last_close[sym] / equity
            elif sym not in momentum:
                targets[sym] = 0.0
            elif momentum[sym] <= 0:
                targets[sym] = 0.0
            elif rank[sym] > self.hold_rank:
                targets[sym] = 0.0
            else:
                kept[sym] = positions[sym] * last_close[sym] / equity

        kept_sum = sum(kept.values())
        if kept_sum > budget:
            kept = {s: w * budget / kept_sum for s, w in kept.items()}
            kept_sum = sum(kept.values())
        targets.update(kept)

        slots = max(0, self.top_n - len(kept))
        entries = []
        for sym in ranked:
            if len(entries) >= slots:
                break
            if sym in held:
                continue
            if momentum[sym] > 0:
                entries.append(sym)
        if entries:
            free = max(0.0, budget - kept_sum)
            weight = min(budget / self.top_n, free / len(entries))
            for sym in entries:
                targets[sym] = weight
        return targets


# ---------------------------------------------------------------- strategy (G1-G10)

class MomentumGuard:
    BLEND_HORIZONS = (63, 126, 252)

    def __init__(self, params):
        self.blend = int(params["blend"])
        self.lookback = int(params["lookback"])
        self.skip = int(params["skip"])
        self.top_n = int(params["top_n"])
        self.hold_rank = int(params["hold_rank"])
        self.rebalance_days = int(params["rebalance_days"])
        self.offset = int(params["offset"])
        self.risk_days = int(params["risk_days"])
        self.trend_sma = int(params["trend_sma"])
        self.regime_sma = int(params["regime_sma"])
        self.min_dollar_volume_m = float(params["min_dollar_volume_m"])
        # G1
        self.need = 253 if self.blend == 1 else self.lookback + self.skip + 1
        self.history_len = max(self.need, self.trend_sma, self.regime_sma, 20)
        # Branch counters, filled by targets(); printed by main().
        self.stats = Counter()

    def window_if_eligible(self, t, seen_bars):
        """G3 minus the strength check: the last `need` bars when eligible, else None."""
        if not seen_bars or seen_bars[-1]["ts"] != t:
            return None
        if len(seen_bars) < self.need:
            return None
        window = seen_bars[-self.need:]
        span_days = (t - window[0]["ts"]) / MS_PER_DAY
        if span_days > (self.need - 1) * 1.6 + 10:
            return None
        for prev, cur in zip(window, window[1:]):
            if prev["close"] <= 0:
                return None
            ratio = cur["close"] / prev["close"]
            if not (0.5 <= ratio <= 2.0):
                return None
        if self.min_dollar_volume_m > 0:
            last20 = seen_bars[-20:]
            mean_dv = sum(b["close"] * b["volume"] for b in last20) / len(last20)
            if mean_dv < self.min_dollar_volume_m * 1e6:
                return None
        if not all(b["close"] > 0 for b in window):
            return None
        return window

    def rank_universe(self, t, seen):
        """G3 + G4: (order, strength) over the eligible symbols."""
        windows = {}
        for sym, bars in seen.items():
            w = self.window_if_eligible(t, bars)
            if w is not None:
                windows[sym] = w

        if self.blend == 0:
            strength = {}
            for sym, w in windows.items():
                s = w[self.lookback]["close"] / w[0]["close"] - 1
                if math.isfinite(s):
                    strength[sym] = s
            order = sorted(strength, key=lambda s: (-strength[s], s))
            return order, strength

        # blend == 1
        returns = {}
        for sym, w in windows.items():
            rs = tuple(w[252]["close"] / w[252 - h]["close"] - 1 for h in self.BLEND_HORIZONS)
            if all(math.isfinite(r) for r in rs) and math.isfinite(sum(rs) / 3):
                returns[sym] = rs
        score = {s: 0.0 for s in returns}
        for i in range(len(self.BLEND_HORIZONS)):
            by_h = sorted(returns, key=lambda s: (-returns[s][i], s))
            for pos, sym in enumerate(by_h):
                score[sym] += pos + 1
        score = {s: v / len(self.BLEND_HORIZONS) for s, v in score.items()}
        order = sorted(score, key=lambda s: (score[s], s))
        strength = {s: sum(rs) / len(rs) for s, rs in returns.items()}
        return order, strength

    def risk_on(self, t, seen):
        """G5 market signal."""
        if self.regime_sma == 0:
            return True
        spy = seen.get("SPY")
        if not spy or spy[-1]["ts"] != t or len(spy) < self.regime_sma:
            return False
        closes = [b["close"] for b in spy[-self.regime_sma:]]
        return spy[-1]["close"] > sum(closes) / len(closes)

    def uptrend(self, bars):
        """G5 stock signal; eligibility not required."""
        if self.trend_sma == 0:
            return True
        if len(bars) < self.trend_sma:
            return False
        closes = [b["close"] for b in bars[-self.trend_sma:]]
        return bars[-1]["close"] > sum(closes) / len(closes)

    def targets(self, t, seen, positions, last_close, equity, day_index, max_gross):
        """Return {symbol: target weight}. Absent symbol = no opinion (no order)."""
        # G2
        k = day_index - self.offset
        if k < 0:
            return {}
        if k % self.rebalance_days == 0:
            kind = "rebalance"
        elif self.risk_days > 0 and k % self.risk_days == 0:
            kind = "signal"
        else:
            return {}
        if equity <= 0:
            return {}
        self.stats[f"{kind} days"] += 1

        # G6
        held = sorted(s for s, q in positions.items() if q > 0 and s in seen)
        if not self.risk_on(t, seen):
            self.stats[f"risk-off {kind} days"] += 1
            if held:
                self.stats[f"risk-off {kind} days with holdings"] += 1
                self.stats["risk-off exits"] += len(held)
            return {s: 0.0 for s in held}

        order, strength = self.rank_universe(t, seen)
        rank = {s: i + 1 for i, s in enumerate(order)}

        budget = min(1.0, max_gross)
        targets = {}
        kept = {}
        for sym in held:
            bars = seen[sym]
            weight_now = positions[sym] * bars[-1]["close"] / equity
            if bars[-1]["ts"] != t:
                kept[sym] = weight_now
                self.stats["kept without a bar today"] += 1
                continue
            if kind == "rebalance":  # G7
                if sym not in strength:
                    reason = "ineligible"
                elif not self.uptrend(bars):
                    reason = "trend"
                elif strength[sym] <= 0:
                    reason = "momentum"
                elif rank[sym] > self.hold_rank:
                    reason = "rank"
                else:
                    reason = None
            else:  # G8
                reason = None if self.uptrend(bars) else "trend"
            if reason is None:
                kept[sym] = weight_now
            else:
                targets[sym] = 0.0
                self.stats[f"{kind} exits: {reason}"] += 1

        # G10
        kept_sum = sum(kept.values())
        if kept_sum > budget:
            self.stats["kept weights scaled"] += 1
            kept = {s: w * budget / kept_sum for s, w in kept.items()}
            kept_sum = sum(kept.values())
        targets.update(kept)

        # G9
        slots = max(0, self.top_n - len(kept))
        entries = []
        for rank, sym in enumerate(order, 1):
            if len(entries) >= slots or rank > self.hold_rank:
                break  # entries stay inside the hold band
            if sym in held:
                continue
            if strength[sym] > 0 and self.uptrend(seen[sym]):
                entries.append(sym)
        if entries:
            free = max(0.0, budget - kept_sum)
            full = budget / self.top_n
            weight = min(full, free / len(entries))
            if weight < full:
                self.stats["entries capped by free cash (days)"] += 1
            self.stats[f"{kind} entries"] += len(entries)
            for sym in entries:
                targets[sym] = weight
        return targets


STRATEGIES = {"momentum_rotation": MomentumRotation, "momentum_guard": MomentumGuard}


# ---------------------------------------------------------------- engine (E1-E7)

def simulate(cfg, bars_dir):
    if cfg["strategy"] not in STRATEGIES:
        raise SystemExit(f"unsupported strategy {cfg['strategy']}")
    if cfg.get("allow_short"):
        raise SystemExit("allow_short=true is not covered by these rules")

    strategy = STRATEGIES[cfg["strategy"]](cfg["params"])
    slip = cfg["slippage_bps"] / 1e4
    fee_rate = cfg["fee_bps"] / 1e4
    min_trade_pct = cfg["min_trade_pct"]
    max_gross = cfg["max_gross"]
    window_start = dt.date.fromisoformat(cfg["window_start"])
    window_end = dt.date.fromisoformat(cfg["window_end"])

    # E1: universe, calendar, decision days, participation.
    universe = {}
    for sym in cfg["symbols"]:
        sb = load_bars(bars_dir, sym)
        if sb is not None and sb.bars:
            universe[sym] = sb
    calendar = sorted({ts for sb in universe.values() for ts in sb.ts})
    last_calendar_ts = calendar[-1]
    decision_days = [t for t in calendar if window_start <= utc_date(t) <= window_end]
    decision_set = set(decision_days)
    participants = {s: sb for s, sb in universe.items() if any(ts in decision_set for ts in sb.ts)}
    non_participants = sorted(set(universe) - set(participants))

    cash = float(cfg["starting_cash"])
    positions = {}       # symbol -> qty
    last_close = {}      # symbol -> last known close
    pending = []         # list of (symbol, signed_qty, is_full_exit, decided_ts)
    out_days = []

    def apply_fill(day_fills, t, sym, signed_qty, price, decided_ts, reason):
        nonlocal cash
        fee = abs(signed_qty) * price * fee_rate
        cash -= signed_qty * price
        cash -= fee
        positions[sym] = positions.get(sym, 0.0) + signed_qty
        if abs(positions[sym]) < 1e-12:
            positions.pop(sym)
        day_fills.append({
            "ts": t, "symbol": sym, "side": "Buy" if signed_qty > 0 else "Sell",
            "qty": abs(signed_qty), "price": price, "fee": fee,
            "decided_ts": decided_ts, "reason": reason,
        })

    for day_index, t in enumerate(decision_days):
        day_fills = []

        # (1) fill yesterday's orders; full exits first; missing bar -> keep waiting.
        still_pending = []
        ordered = [o for o in pending if o[2]] + [o for o in pending if not o[2]]
        for sym, signed_qty, is_full_exit, decided_ts in ordered:
            bar = participants[sym].bar_on(t)
            if bar is None:
                still_pending.append((sym, signed_qty, is_full_exit, decided_ts))
                continue
            price = bar["open"] * (1 + slip) if signed_qty > 0 else bar["open"] * (1 - slip)
            apply_fill(day_fills, t, sym, signed_qty, price, decided_ts, "exit" if is_full_exit else "order")
        pending = still_pending

        # (2) mark.
        for sym, sb in participants.items():
            bar = sb.bar_on(t)
            if bar is not None:
                last_close[sym] = bar["close"]

        # (3) forced close of held symbols whose file ends at or before t.
        if t != last_calendar_ts:
            for sym in sorted(positions):
                if positions[sym] > 0 and not participants[sym].has_bar_after(t):
                    price = last_close[sym] * (1 - slip)
                    apply_fill(day_fills, t, sym, -positions[sym], price, t, "forced close")

        # (4) equity.
        equity = cash + sum(q * last_close[s] for s, q in positions.items())

        # (5) what the strategy sees.
        seen = {}
        for sym, sb in participants.items():
            if sb.count_upto(t) == 0:
                continue
            if sb.ts[-1] < t:
                continue
            seen[sym] = sb.last_k_upto(t, strategy.history_len)

        # (6) targets -> orders.
        targets = strategy.targets(t, seen, positions, last_close, equity, day_index, max_gross)
        new_orders = []
        for sym in sorted(targets):
            bar = participants[sym].bar_on(t)
            if bar is None:
                continue
            weight = targets[sym]
            current = positions.get(sym, 0.0)
            close_t = bar["close"]
            if weight == 0:
                if current != 0:
                    new_orders.append((sym, -current, True, t))
                continue
            delta = weight * equity / close_t - current
            if abs(delta * close_t) < min_trade_pct * equity:
                continue
            new_orders.append((sym, delta, False, t))
        pending.extend(new_orders)

        out_days.append({
            "ts": t, "equity": equity, "cash": cash,
            "positions": dict(positions), "fills": day_fills,
        })

    return out_days, non_participants, getattr(strategy, "stats", None)


# ---------------------------------------------------------------- comparison

def compare(engine_days, my_days, max_trades_per_week):
    mismatches = []

    engine_ts = [d["ts"] for d in engine_days]
    my_ts = [d["ts"] for d in my_days]
    if engine_ts != my_ts:
        mismatches.append({"kind": "calendar", "engine_days": len(engine_ts), "my_days": len(my_ts),
                           "first_diff": next((f"{utc_date(a)} vs {utc_date(b)}"
                                               for a, b in zip(engine_ts, my_ts) if a != b), None)})

    # fills: keyed by (session date, symbol, side), in order of appearance.
    def keyed(days):
        out = {}
        for d in days:
            for f in d["fills"]:
                out.setdefault((str(utc_date(d["ts"])), f["symbol"], f["side"]), []).append(f)
        return out

    eng_fills = keyed(engine_days)
    my_fills = keyed(my_days)
    for key in sorted(set(eng_fills) | set(my_fills)):
        e_list = eng_fills.get(key, [])
        m_list = my_fills.get(key, [])
        for i in range(max(len(e_list), len(m_list))):
            e = e_list[i] if i < len(e_list) else None
            m = m_list[i] if i < len(m_list) else None
            if e is None or m is None:
                mismatches.append({"kind": "fill missing in " + ("engine" if e is None else "mine"),
                                   "date": key[0], "symbol": key[1], "side": key[2],
                                   "engine": e, "mine": m})
                continue
            qerr = rel_err(e["qty"], m["qty"])
            perr = rel_err(e["price"], m["price"])
            if qerr > QTY_REL_TOL or perr > PRICE_REL_TOL:
                mismatches.append({"kind": "fill qty/price", "date": key[0], "symbol": key[1],
                                   "side": key[2], "engine_qty": e["qty"], "my_qty": m["qty"],
                                   "qty_rel_err": qerr, "engine_price": e["price"],
                                   "my_price": m["price"], "price_rel_err": perr})

    # equity and cash per day.
    max_equity_err = 0.0
    max_cash_err = 0.0
    my_by_ts = {d["ts"]: d for d in my_days}
    for e in engine_days:
        m = my_by_ts.get(e["ts"])
        if m is None:
            continue
        eq_err = rel_err(e["equity"], m["equity"])
        # cash can sit near zero, so scale its error by equity rather than by itself.
        cash_err = abs(e["cash"] - m["cash"]) / max(abs(e["equity"]), 1.0)
        max_equity_err = max(max_equity_err, eq_err)
        max_cash_err = max(max_cash_err, cash_err)
        if eq_err > EQUITY_REL_TOL or cash_err > EQUITY_REL_TOL:
            mismatches.append({"kind": "equity/cash", "date": str(utc_date(e["ts"])),
                               "engine_equity": e["equity"], "my_equity": m["equity"],
                               "engine_cash": e["cash"], "my_cash": m["cash"]})

    # E7: weekly cap must not bind.
    def busiest(days):
        weeks = Counter()
        for d in days:
            weeks[iso_week(d["ts"])] += len(d["fills"])
        return weeks.most_common(1)[0] if weeks else ("-", 0)

    eng_busy = busiest(engine_days)
    my_busy = busiest(my_days)
    for who, (week, n) in (("engine", eng_busy), ("mine", my_busy)):
        if n > max_trades_per_week:
            mismatches.append({"kind": "weekly cap binds (not modelled)", "who": who,
                               "week": week, "fills": n, "cap": max_trades_per_week})

    mismatches.sort(key=lambda m: m.get("date", ""))
    fill_mismatches = sum(1 for m in mismatches if m["kind"].startswith("fill"))
    return mismatches, fill_mismatches, max_equity_err, max_cash_err, eng_busy, my_busy


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--bars", required=True, help="directory of <SYMBOL>.jsonl daily bars")
    ap.add_argument("--run", required=True, help="engine run JSON")
    args = ap.parse_args()

    with open(args.run) as fh:
        run = json.load(fh)
    cfg = run["config"]
    window_end = dt.date.fromisoformat(cfg["window_end"])
    engine_days = [d for d in run["days"] if utc_date(d["ts"]) <= window_end]

    my_days, non_participants, branch_stats = simulate(cfg, args.bars)

    mismatches, fill_mm, max_eq_err, max_cash_err, eng_busy, my_busy = compare(
        engine_days, my_days, cfg["max_trades_per_week"])

    n_eng = sum(len(d["fills"]) for d in engine_days)
    n_mine = sum(len(d["fills"]) for d in my_days)
    print(f"run          {os.path.basename(args.run)}  ({cfg['window_start']} .. {cfg['window_end']})")
    print(f"days         engine {len(engine_days)}  mine {len(my_days)}")
    print(f"fills        engine {n_eng}  mine {n_mine}  fill mismatches {fill_mm}")
    print(f"non-participating symbols (mine) {non_participants}")
    print(f"engine skipped_symbols           {sorted(cfg.get('skipped_symbols', []))}")
    print(f"max rel equity err {max_eq_err:.3e}   max cash err (/equity) {max_cash_err:.3e}")
    print(f"busiest ISO week  engine {eng_busy[0]} ({eng_busy[1]} fills)  "
          f"mine {my_busy[0]} ({my_busy[1]} fills)  cap {cfg['max_trades_per_week']}")
    if branch_stats is not None:
        print("branches (mine)  " + json.dumps(dict(sorted(branch_stats.items()))))
    print(f"total mismatches {len(mismatches)}")
    for m in mismatches[:3]:
        print("  " + json.dumps(m, default=str))
    ok = not mismatches
    print("RESULT", "MATCH" if ok else "MISMATCH")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
