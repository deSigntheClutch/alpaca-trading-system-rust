#!/usr/bin/env python3
"""Independent re-implementation of the momentum_rotation and momentum_guard backtests,
for checking the engine.

What it is for
    The Rust backtester writes a run file (config, per-day equity/cash/positions/fills,
    metrics). This script re-simulates the same run from the raw daily bars, using only
    the written rules (engine rules E1-E7; momentum_rotation rules S1-S6; momentum_guard
    rules G1-G10, V and the sleeves rule), and compares every fill and every day's equity
    and cash against the engine's output. config.strategy picks the strategy; the engine
    part is shared.

momentum_guard (G1-G10), as implemented in MomentumGuard below
    G1  need = 253 if blend == 1 else lookback + skip + 1; the strategy sees each
        symbol's last max(need, trend_sma, regime_sma, 20, 21) bars with ts <= today
        (21 is for rule V; it changes nothing when V is off).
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
    V   volatility target (params.vol_target_pct; missing key = 0 = off). Revised:
        the 20 returns end with today's, and scaling up is capped at one slot per name.
        V1 On either kind of decision day, risk-on only, after G7-G10: planned =
           targets with weight > 0, S = their sum; nothing when off or S <= 0.
        V2 m_i = number of seen closes of planned symbol i (c_i[m_i - 1] = today).
           For j = 20 down to 1, book return =
           sum over planned of (w_i / S) * (c_i[m_i - j] / c_i[m_i - j - 1] - 1);
           j = 1 is today's return, j = 20 reaches c_i[m_i - 21], so 21 closes. A
           planned symbol with < 21 seen closes adds 0 to every step. Aligned by
           position in each symbol's own bars, not by date.
        V3 vol = population stdev of the 20 returns * sqrt(252).
        V4 budget = min(1, max_gross); g = budget * min(1, (vol_target_pct / 100) / vol)
           when vol > 0, else budget. Non-finite vol: book unchanged.
        V5 S > 1.15 g: every planned weight * g / S.
        V6 S < 0.85 g: slot = budget / top_n; each planned w -> min(w * g / S,
           max(w, slot)). A name below a slot rises to at most a slot, one at or
           above a slot stays, the rest stays cash.
        V7 Otherwise unchanged. Exits (weight 0) are never touched.
        Run with --self-test to check V against hand-computed cases.
    Sleeves (params.sleeves; missing key = 1 = one book). K > 1: K independent books,
        each starting_cash / K, same config, book i (0-based) with offset
        (offset + i * rebalance_days // K) % rebalance_days. Merged day = sum of the
        books' equity and cash; fills concatenated in book order, reason prefixed
        "S<i+1>: ". Fills are matched per (date, book, symbol, side), the engine's book
        read from that prefix. max_trades_per_week (None = no cap) is per book, so the
        E7 "cap must not bind" check counts fills per (ISO week, book).
    For guard runs the script also prints how often each branch fired in its own
    simulation (risk-off days, exits by reason, refills at a signal check, scaled
    kept weights, entries capped by free cash, rule V scaled down / topped up (names
    raised / left) / inside the band / non-finite vol, days with a symbol held in two
    or more books). With sleeves the strategy
    counters are summed over books, so a "day" there is a book-day.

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
    python3 -I recompute_momentum_rotation.py --self-test
Exit code 0 on a full match (or all self-tests passing), 1 otherwise.
"""

import argparse
import bisect
import datetime as dt
import json
import math
import os
import re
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
        # Rule V; runs made before the key existed have it off.
        self.vol_target_pct = float(params.get("vol_target_pct", 0))
        # G1 (21 added by rule V: twenty returns need twenty-one closes)
        self.need = 253 if self.blend == 1 else self.lookback + self.skip + 1
        self.history_len = max(self.need, self.trend_sma, self.regime_sma, 20, 21)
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

        self.vol_target(seen, targets, budget)
        return targets

    VOL_DAYS = 20
    VOL_BAND = 0.15

    def book_vol(self, seen, planned, total):
        """Rule V2-V3: annualised population stdev of the planned book's last 20 daily
        returns, today's return included (step j = 1). May be non-finite."""
        returns = []
        for j in range(self.VOL_DAYS, 0, -1):
            r = 0.0
            for sym, w in planned.items():
                closes = [b["close"] for b in seen[sym]]
                m = len(closes)  # closes[m - 1] is today's close
                if m < self.VOL_DAYS + 1:
                    if j == self.VOL_DAYS:
                        self.stats["vol target: planned symbol with < 21 bars"] += 1
                    continue
                prev, cur = closes[m - j - 1], closes[m - j]
                # Python raises on x / 0; IEEE division gives inf / nan, which V4 catches.
                ratio = cur / prev if prev != 0 else (math.nan if cur == 0 else math.copysign(math.inf, cur))
                r += (w / total) * (ratio - 1)
            returns.append(r)
        mean = sum(returns) / len(returns)
        return math.sqrt(sum((x - mean) ** 2 for x in returns) / len(returns)) * math.sqrt(252)

    def vol_target(self, seen, targets, budget):
        """Rule V, in place on `targets`. Called only on risk-on decision days."""
        planned = {s: w for s, w in targets.items() if w > 0}
        total = sum(planned.values())
        if self.vol_target_pct == 0 or total <= 0:  # V1
            return
        vol = self.book_vol(seen, planned, total)
        if not math.isfinite(vol):  # V4
            self.stats["vol target: non-finite vol"] += 1
            return
        g = budget * min(1.0, (self.vol_target_pct / 100) / vol) if vol > 0 else budget
        if total > (1 + self.VOL_BAND) * g:  # V5
            self.stats["vol target: scaled down"] += 1
            for sym, w in planned.items():
                targets[sym] = w * g / total
        elif total < (1 - self.VOL_BAND) * g:  # V6: up to one slot per name, rest stays cash
            self.stats["vol target: topped up"] += 1
            slot = budget / self.top_n
            for sym, w in planned.items():
                new_w = min(w * g / total, max(w, slot))
                if new_w != w:
                    targets[sym] = new_w
                    self.stats["vol target: names raised by top-up"] += 1
                else:
                    self.stats["vol target: names left by top-up"] += 1
        else:  # V7
            self.stats["vol target: inside band"] += 1


STRATEGIES = {"momentum_rotation": MomentumRotation, "momentum_guard": MomentumGuard}


# ---------------------------------------------------------------- engine (E1-E7)

def simulate(cfg, bars_dir):
    """Rule S: split into `sleeves` independent books and merge them; 1 = one book."""
    if cfg["strategy"] not in STRATEGIES:
        raise SystemExit(f"unsupported strategy {cfg['strategy']}")
    if cfg.get("allow_short"):
        raise SystemExit("allow_short=true is not covered by these rules")

    params = cfg["params"]
    sleeves = int(params.get("sleeves", 1)) if cfg["strategy"] == "momentum_guard" else 1
    bars_cache = {}
    if sleeves <= 1:
        days, non_participants, stats = simulate_book(cfg, bars_dir, params, cfg["starting_cash"], bars_cache)
        for d in days:
            for f in d["fills"]:
                f["book"] = 1
        return days, non_participants, stats

    rebalance_days = int(params["rebalance_days"])
    offset = int(params["offset"])
    books = []
    stats = Counter()
    for i in range(sleeves):
        p = dict(params)
        p["offset"] = (offset + i * rebalance_days // sleeves) % rebalance_days
        days, non_participants, book_stats = simulate_book(
            cfg, bars_dir, p, cfg["starting_cash"] / sleeves, bars_cache)
        books.append(days)
        stats.update(book_stats)
        stats[f"book S{i + 1} offset"] = p["offset"]

    merged = []
    for day_idx, first in enumerate(books[0]):
        fills = []
        holders = Counter()
        for b, days in enumerate(books, 1):
            d = days[day_idx]
            assert d["ts"] == first["ts"]
            for f in d["fills"]:
                fills.append(dict(f, reason=f"S{b}: {f['reason']}", book=b))
            holders.update(s for s, q in d["positions"].items() if q > 0)
        shared = sorted(s for s, n in holders.items() if n > 1)
        if shared:
            stats["days with a symbol held in two or more books"] += 1
        merged.append({
            "ts": first["ts"],
            "equity": sum(days[day_idx]["equity"] for days in books),
            "cash": sum(days[day_idx]["cash"] for days in books),
            "fills": fills,
        })
    return merged, non_participants, stats


def simulate_book(cfg, bars_dir, params, starting_cash, bars_cache):
    """One book (E1-E7) with its own cash and positions."""
    strategy = STRATEGIES[cfg["strategy"]](params)
    slip = cfg["slippage_bps"] / 1e4
    fee_rate = cfg["fee_bps"] / 1e4
    min_trade_pct = cfg["min_trade_pct"]
    max_gross = cfg["max_gross"]
    window_start = dt.date.fromisoformat(cfg["window_start"])
    window_end = dt.date.fromisoformat(cfg["window_end"])

    # E1: universe, calendar, decision days, participation.
    universe = {}
    for sym in cfg["symbols"]:
        if sym not in bars_cache:
            bars_cache[sym] = load_bars(bars_dir, sym)
        sb = bars_cache[sym]
        if sb is not None and sb.bars:
            universe[sym] = sb
    calendar = sorted({ts for sb in universe.values() for ts in sb.ts})
    last_calendar_ts = calendar[-1]
    decision_days = [t for t in calendar if window_start <= utc_date(t) <= window_end]
    decision_set = set(decision_days)
    participants = {s: sb for s, sb in universe.items() if any(ts in decision_set for ts in sb.ts)}
    non_participants = sorted(set(universe) - set(participants))

    cash = float(starting_cash)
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

def fill_book(fill, sleeves):
    """Rule S: which book a fill belongs to. Mine carry `book`; the engine's carry an
    "S<k>: " reason prefix when sleeves > 1. A sleeve run fill without one is book 0,
    so it can never pair with one of mine."""
    if "book" in fill:
        return fill["book"]
    if sleeves <= 1:
        return 1
    m = re.match(r"S(\d+): ", fill.get("reason") or "")
    return int(m.group(1)) if m else 0


def compare(engine_days, my_days, max_trades_per_week, sleeves=1):
    mismatches = []

    engine_ts = [d["ts"] for d in engine_days]
    my_ts = [d["ts"] for d in my_days]
    if engine_ts != my_ts:
        mismatches.append({"kind": "calendar", "engine_days": len(engine_ts), "my_days": len(my_ts),
                           "first_diff": next((f"{utc_date(a)} vs {utc_date(b)}"
                                               for a, b in zip(engine_ts, my_ts) if a != b), None)})

    # fills: keyed by (session date, book, symbol, side), in order of appearance.
    def keyed(days):
        out = {}
        for d in days:
            for f in d["fills"]:
                key = (str(utc_date(d["ts"])), fill_book(f, sleeves), f["symbol"], f["side"])
                out.setdefault(key, []).append(f)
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
                                   "date": key[0], "book": key[1], "symbol": key[2], "side": key[3],
                                   "engine": e, "mine": m})
                continue
            qerr = rel_err(e["qty"], m["qty"])
            perr = rel_err(e["price"], m["price"])
            if qerr > QTY_REL_TOL or perr > PRICE_REL_TOL:
                mismatches.append({"kind": "fill qty/price", "date": key[0], "book": key[1],
                                   "symbol": key[2], "side": key[3],
                                   "engine_qty": e["qty"], "my_qty": m["qty"],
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

    # E7: weekly cap must not bind. Rule S: the cap is per book, so count per book.
    def busiest(days):
        weeks = Counter()
        for d in days:
            for f in d["fills"]:
                weeks[(iso_week(d["ts"]), fill_book(f, sleeves))] += 1
        if not weeks:
            return ("-", 0)
        (week, book), n = weeks.most_common(1)[0]
        return (week if sleeves <= 1 else f"{week} book S{book}", n)

    eng_busy = busiest(engine_days)
    my_busy = busiest(my_days)
    for who, (week, n) in (("engine", eng_busy), ("mine", my_busy)):
        if max_trades_per_week is not None and n > max_trades_per_week:
            mismatches.append({"kind": "weekly cap binds (not modelled)", "who": who,
                               "week": week, "fills": n, "cap": max_trades_per_week})

    mismatches.sort(key=lambda m: m.get("date", ""))
    fill_mismatches = sum(1 for m in mismatches if m["kind"].startswith("fill"))
    return mismatches, fill_mismatches, max_equity_err, max_cash_err, eng_busy, my_busy


def self_test():
    """Rule V on hand-built closes, against hand-computed numbers. No bars, no run file."""
    def guard(top_n, vol_target_pct):
        return MomentumGuard({
            "blend": 0, "lookback": 5, "skip": 0, "top_n": top_n, "hold_rank": top_n,
            "rebalance_days": 1, "offset": 0, "risk_days": 0, "trend_sma": 0,
            "regime_sma": 0, "min_dollar_volume_m": 0, "vol_target_pct": vol_target_pct})

    def bars(closes):
        return [{"close": c} for c in closes]

    def close(a, b, tol=1e-12):
        return abs(a - b) <= tol * max(1.0, abs(a), abs(b))

    flat21 = [100.0] * 21
    up_today = [100.0] * 20 + [110.0]  # only move: today's +10%
    # Returns are 19 zeros and 0.1: mean 0.005, population var
    # (19 * 0.005^2 + 0.095^2) / 20 = 0.000475, vol = sqrt(0.000475 * 252) = sqrt(0.1197).
    vol_up = math.sqrt(0.1197)
    results = []

    def check(name, ok, detail=""):
        results.append(ok)
        print(f"  {'PASS' if ok else 'FAIL'}  {name}" + (f"   {detail}" if detail else ""))

    def run_v(top_n, pct, seen_closes, targets, budget=1.0):
        g = guard(top_n, pct)
        t = dict(targets)
        g.vol_target({s: bars(c) for s, c in seen_closes.items()}, t, budget)
        return t, g

    print("rule V self-test")
    g = guard(4, 10)
    v_flat = g.book_vol({"A": bars(flat21)}, {"A": 1.0}, 1.0)
    v_up = g.book_vol({"A": bars(up_today)}, {"A": 1.0}, 1.0)
    check("a move on today's bar changes vol (flat 0 -> sqrt(0.1197))",
          v_flat == 0.0 and close(v_up, vol_up), f"flat {v_flat}, up today {v_up!r}")

    v_20 = g.book_vol({"A": bars(up_today[1:])}, {"A": 1.0}, 1.0)
    check("exactly 21 closes are enough; 20 closes add 0", close(v_up, vol_up) and v_20 == 0.0,
          f"21 closes {v_up!r}, 20 closes {v_20}")

    v_22 = g.book_vol({"A": bars([50.0] + up_today)}, {"A": 1.0}, 1.0)
    check("window is the last 20 returns (a jump at c[m-22] is outside it)", close(v_22, vol_up), f"{v_22!r}")

    v_half = g.book_vol({"A": bars(up_today[1:]), "B": bars(up_today)}, {"A": 0.5, "B": 0.5}, 1.0)
    check("a short symbol adds 0 but keeps its weight in S (vol halves)", close(v_half, vol_up / 2),
          f"{v_half!r} vs {vol_up / 2!r}")

    # Scale down: g = 0.1 / sqrt(0.1197) = 0.28904; S = 0.5 > 1.15 g -> A = 0.5 * g / 0.5 = g.
    g_down = 0.1 / vol_up
    t, _ = run_v(2, 10, {"A": up_today}, {"A": 0.5, "X": 0.0})
    check("scale down: A -> g, exit X untouched", close(t["A"], g_down) and t["X"] == 0.0,
          f"A {t['A']!r} vs g {g_down!r}, X {t['X']}")

    # Top-up, vol 0.346 under a 50% target -> g = budget = 1; slot = 1 / 4.
    t, _ = run_v(4, 50, {"A": up_today}, {"A": 0.25})
    check("top-up: one name at one slot stays one slot (old rule made it 1.0)", t["A"] == 0.25, f"A {t['A']}")
    t, _ = run_v(4, 50, {"A": up_today, "B": up_today}, {"A": 0.1, "B": 0.3})
    check("top-up: A 0.1 -> slot 0.25 (cap binds), B 0.3 >= slot stays",
          close(t["A"], 0.25) and t["B"] == 0.3, f"A {t['A']!r}, B {t['B']}")
    t, _ = run_v(4, 50, {"A": up_today, "B": up_today}, {"A": 0.05, "B": 0.6})
    check("top-up: A 0.05 -> 0.05 / 0.65 below slot, B 0.6 stays",
          close(t["A"], 0.05 / 0.65) and t["B"] == 0.6, f"A {t['A']!r}, B {t['B']}")

    # Vol-limited g = 0.2 / sqrt(0.1197) = 0.57807; slot = 1/3; S = 0.3 < 0.85 g.
    # A -> min(0.1 g / 0.3, 1/3) = g / 3; B -> min(0.2 g / 0.3, 1/3) = 1/3; sum 0.526 <= g.
    g_up = 0.2 / vol_up
    t, _ = run_v(3, 20, {"A": up_today, "B": up_today}, {"A": 0.1, "B": 0.2})
    total = t["A"] + t["B"]
    check("top-up: sum after top-up not above g",
          close(t["A"], g_up / 3) and close(t["B"], 1 / 3) and total <= g_up + 1e-12,
          f"A {t['A']!r}, B {t['B']!r}, sum {total!r}, g {g_up!r}")

    # Dead band, vol 0 -> g = 1: S = 0.9, and the two edges 0.85 and 1.15 are inside.
    for w in ({"A": 0.45, "B": 0.45}, {"A": 0.85}, {"A": 1.15}):
        t, st = run_v(4, 10, {s: flat21 for s in w}, w)
        check(f"dead band: S = {sum(w.values())} unchanged", t == w and st.stats["vol target: inside band"] == 1, f"{t}")

    t, _ = run_v(4, 0, {"A": up_today}, {"A": 0.25})
    check("off (vol_target_pct = 0): unchanged", t == {"A": 0.25}, f"{t}")
    t, st = run_v(4, 10, {"A": [100.0] * 19 + [0.0, 100.0]}, {"A": 0.25})
    check("non-finite vol (a zero close): unchanged",
          t == {"A": 0.25} and st.stats["vol target: non-finite vol"] == 1, f"{t}")

    ok = all(results)
    print(f"self-test {sum(results)}/{len(results)} passed")
    print("RESULT", "PASS" if ok else "FAIL")
    sys.exit(0 if ok else 1)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--bars", help="directory of <SYMBOL>.jsonl daily bars")
    ap.add_argument("--run", help="engine run JSON")
    ap.add_argument("--self-test", action="store_true", help="check rule V on hand-built inputs and exit")
    args = ap.parse_args()
    if args.self_test:
        self_test()
    if not args.bars or not args.run:
        ap.error("--bars and --run are required (unless --self-test)")

    with open(args.run) as fh:
        run = json.load(fh)
    cfg = run["config"]
    window_end = dt.date.fromisoformat(cfg["window_end"])
    engine_days = [d for d in run["days"] if utc_date(d["ts"]) <= window_end]

    my_days, non_participants, branch_stats = simulate(cfg, args.bars)

    sleeves = int(cfg["params"].get("sleeves", 1)) if cfg["strategy"] == "momentum_guard" else 1
    mismatches, fill_mm, max_eq_err, max_cash_err, eng_busy, my_busy = compare(
        engine_days, my_days, cfg.get("max_trades_per_week"), sleeves)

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
