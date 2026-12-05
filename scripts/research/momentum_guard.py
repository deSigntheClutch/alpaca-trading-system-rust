#!/usr/bin/env python3
"""Search, selection and checks for the `momentum_guard` strategy (#121). Standard library only.

`docs/research/momentum-guard.md` is the plan this implements. Three steps, in this order:

    search  5940 parameter sets x 3 rebalance offsets on 2021-07-01..2026-12-03, scored per year 2022-2026
    select  the rule of section 5: clear "no losing year", then the smoothed compound rate, fewer trades break ties
    check   the chosen set on 2018-2021 (never used by `select`), rolling 12 months, fresh start each year,
            leave-the-best-name-out, costs x3, and the signal timeline

It talks to the read-only `web` binary:

    PORT=8097 BAR_STORE=data/bars PORTFOLIO_STORE=/tmp/pf-guard ./target/release/web
    python3 scripts/research/momentum_guard.py search --api http://127.0.0.1:8097
    python3 scripts/research/momentum_guard.py select
    python3 scripts/research/momentum_guard.py check  --api http://127.0.0.1:8097

`run()` refuses any window that starts before the search window unless the caller is `check`, and `check`
refuses to run before `select` has written its choice: 2018-2021 cannot leak into the selection by accident.
"""
import argparse
import collections
import concurrent.futures
import csv
import datetime
import itertools
import json
import math
import os
import statistics
import sys
import urllib.error
import urllib.request

SEARCH_START, END = "2021-07-01", "2026-12-31"  # 2021 H2 is warm-up only
SELECT_YEARS = [2022, 2023, 2024, 2025, 2026]
HOLDOUT_START = "2017-07-03"  # 2017 H2 is warm-up only
HOLDOUT_YEARS = [2018, 2019, 2020, 2021]

# The search space of section 5, fixed before any backtest of the strategy.
SIGNALS = [("blend", 0, 0)] + [("single", L, S) for L in (42, 63, 84, 126, 252) for S in (0, 21)]
LOOKBACKS = [42, 63, 84, 126, 252]
TOP_N = [1, 2, 3, 5]
HOLD_MULT = [1, 2, 3]  # hold_rank = top_n * hold_mult
CADENCES = [(5, 0), (10, 0), (20, 0), (10, 5), (20, 5)]  # (rebalance_days, risk_days)
TREND = [0, 50, 100]  # the per-stock signal
REGIME = [0, 100, 200]  # the market signal
OFFSETS = {3: {5: [0, 2, 4], 10: [0, 3, 7], 20: [0, 7, 13]}, 5: {5: [0, 1, 2, 3, 4], 10: [0, 2, 4, 6, 8], 20: [0, 4, 8, 12, 16]}}
# Which cadences count as "one step apart" when smoothing over neighbours.
CADENCE_NEIGHBOURS = {
    (5, 0): [(10, 0), (10, 5)],
    (10, 0): [(5, 0), (20, 0), (10, 5)],
    (20, 0): [(10, 0), (20, 5)],
    (10, 5): [(5, 0), (20, 5), (10, 0)],
    (20, 5): [(10, 5), (20, 0)],
}
BOOK = {
    "starting_cash": 100000,
    "fee_bps": 5,
    "slippage_bps": 5,
    "max_gross": 1.0,
    "allow_short": False,
    "min_trade_pct": 0.005,
    "benchmark": "SPY",
    "monthly_target": 0.10,
    "max_trades_per_week": 10,
    "persist": False,
}
FIELDS = ["kind", "lookback", "skip", "top_n", "hold_mult", "reb", "risk", "trend", "regime"]


def keys():
    return [(kind, L, S, n, h, reb, risk, t, r) for (kind, L, S), n, h, (reb, risk), t, r in itertools.product(SIGNALS, TOP_N, HOLD_MULT, CADENCES, TREND, REGIME)]


def params(k, offset):
    kind, L, S, n, h, reb, risk, trend, regime = k
    return {
        "blend": 1 if kind == "blend" else 0,
        "lookback": L or 126,  # ignored when blend is on
        "skip": S if kind == "single" else 21,
        "top_n": n,
        "hold_rank": n * h,
        "rebalance_days": reb,
        "risk_days": risk,
        "offset": offset,
        "trend_sma": trend,
        "regime_sma": regime,
        "min_dollar_volume_m": 20,
    }


def label(k):
    kind, L, S, n, h, reb, risk, trend, regime = k
    rank = "blend" if kind == "blend" else f"L{L} S{S}"
    cadence = f"every {reb}" + (f" + signals every {risk}" if risk else "")
    return f"{rank} · top {n}, hold to {n * h} · {cadence} · stock avg {trend or 'off'} · market avg {regime or 'off'}"


def http(api, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(api + path, data=data, headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=600) as res:
            return json.load(res)
    except urllib.error.HTTPError as e:
        sys.exit(f"HTTP {e.code} from {path}: {e.read().decode()[:400]}")


def pool(api, csv_path):
    listed = [row["symbol"] for row in csv.DictReader(open(csv_path))]
    stored = {u["symbol"] for u in http(api, "/api/portfolio/universe")}
    return [s for s in listed if s in stored]


def run(api, symbols, strategy, p, start, end, holdout_ok=False, detail=False, **book):
    if start < SEARCH_START and not holdout_ok:
        sys.exit(f"refused: {start} is before the search window; 2018-2021 is kept out of the selection")
    body = {"symbols": symbols, "strategy": strategy, "params": p, "start": start, "end": end, **BOOK, "detail": detail, **book}
    return http(api, "/api/portfolio/run", body)


def yearly(monthly, field="ret"):
    out = {}
    for m in monthly:
        if m[field] is None:
            continue
        y = int(m["month"][:4])
        out[y] = (1 + out.get(y, 0.0)) * (1 + m[field]) - 1
    return out


def geo(values):
    return math.exp(statistics.mean(math.log1p(max(v, -0.999)) for v in values)) - 1


def pct(x, digits=0):
    return f"{x * 100:+.{digits}f}%"


# ---------------------------------------------------------------- search


def cmd_search(args):
    symbols = pool(args.api, args.universe)
    ks = keys()
    jobs = [(k, o) for k in ks for o in OFFSETS[3][k[5]]]
    print(f"{len(symbols)} symbols · {len(ks)} parameter sets · {len(jobs)} backtests · {SEARCH_START}..{END}")

    def one(job):
        k, offset = job
        m = run(args.api, symbols, "momentum_guard", params(k, offset), SEARCH_START, END)["metrics"]
        yr = yearly(m["monthly"])
        return list(k) + [offset] + [f"{yr.get(y, 0.0):.6f}" for y in SELECT_YEARS] + [f"{m['max_drawdown']:.6f}", f"{m['turnover']:.3f}", m["num_trades"], m["max_trades_in_week"]]

    os.makedirs(args.out, exist_ok=True)
    path = os.path.join(args.out, "guard_search.csv")
    done = 0
    with concurrent.futures.ThreadPoolExecutor(6) as ex, open(path, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(FIELDS + ["offset"] + [f"y{y}" for y in SELECT_YEARS] + ["max_drawdown", "turnover", "round_trips", "busiest_week"])
        for row in ex.map(one, jobs):
            w.writerow(row)
            done += 1
            if done % 3000 == 0:
                print(f"  {done}/{len(jobs)}", flush=True)
    print(f"wrote {path}")


# ---------------------------------------------------------------- select


def load(out):
    table = {}
    for row in csv.DictReader(open(os.path.join(out, "guard_search.csv"))):
        k = (row["kind"],) + tuple(int(row[f]) for f in FIELDS[1:])
        e = table.setdefault(k, {"cells": {}, "trips": [], "mdd": [], "busiest": 0})
        e["cells"][int(row["offset"])] = {y: float(row[f"y{y}"]) for y in SELECT_YEARS}
        e["trips"].append(int(row["round_trips"]))
        e["mdd"].append(float(row["max_drawdown"]))
        e["busiest"] = max(e["busiest"], int(row["busiest_week"]))
    assert set(table) == set(keys()), "guard_search.csv does not cover the search space"
    for k, e in table.items():
        assert sorted(e["cells"]) == OFFSETS[3][k[5]], f"missing an offset for {k}"
        e["year"] = {y: statistics.mean(c[y] for c in e["cells"].values()) for y in SELECT_YEARS}
        e["min_year"] = min(e["year"].values())
        e["worst_cell"] = min(c[y] for c in e["cells"].values() for y in SELECT_YEARS)
        e["rate"] = geo(e["year"].values())
        e["trips_per_year"] = statistics.mean(e["trips"]) / 5.4
    return table


def step(values, v):
    i = values.index(v)
    return [values[j] for j in (i - 1, i + 1) if 0 <= j < len(values)]


def neighbours(k):
    """Parameter sets one step away in exactly one dimension."""
    kind, L, S, n, h, reb, risk, trend, regime = k
    out = []
    if kind == "single":
        out += [(kind, x, S, n, h, reb, risk, trend, regime) for x in step(LOOKBACKS, L)]
        out.append((kind, L, 21 - S, n, h, reb, risk, trend, regime))
    out += [(kind, L, S, x, h, reb, risk, trend, regime) for x in step(TOP_N, n)]
    out += [(kind, L, S, n, x, reb, risk, trend, regime) for x in step(HOLD_MULT, h)]
    out += [(kind, L, S, n, h, r2, k2, trend, regime) for r2, k2 in CADENCE_NEIGHBOURS[(reb, risk)]]
    out += [(kind, L, S, n, h, reb, risk, x, regime) for x in step(TREND, trend)]
    out += [(kind, L, S, n, h, reb, risk, trend, x) for x in step(REGIME, regime)]
    return out


def choose(table):
    """Section 5 of the plan, as written. Returns the choice and what had to be relaxed."""
    for level in (0.0, -0.05, -0.10):
        passers = {k for k, e in table.items() if e["min_year"] >= level and e["worst_cell"] >= -0.20}
        if passers:
            break
    else:
        sys.exit("no parameter set clears even the -10% floor")
    for fraction in (2 / 3, 1 / 2, 0.0):
        solid = [k for k in passers if sum(n in passers for n in neighbours(k)) >= fraction * len(neighbours(k))]
        if solid:
            break
    smooth = {k: statistics.mean(math.log1p(table[n]["rate"]) for n in [k] + neighbours(k)) for k in solid}
    best = max(smooth.values())
    near = [k for k in solid if math.expm1(best) - math.expm1(smooth[k]) < 0.01]
    pick = min(near, key=lambda k: (table[k]["trips_per_year"], -smooth[k], k))
    return pick, {"level": level, "passers": len(passers), "neighbour_fraction": fraction, "solid": len(solid), "near_ties": len(near), "smooth": smooth}


def cmd_select(args):
    table = load(args.out)
    ks = sorted(table)
    print(f"{len(ks)} parameter sets, 3 offsets each, years {SELECT_YEARS[0]}-{SELECT_YEARS[-1]}")
    print(f"compound annual rate across the whole space: min {pct(min(e['rate'] for e in table.values()))} · median {pct(statistics.median(e['rate'] for e in table.values()))} · max {pct(max(e['rate'] for e in table.values()))}")
    for level in (0.0, -0.05, -0.10):
        n = sum(1 for e in table.values() if e["min_year"] >= level and e["worst_cell"] >= -0.20)
        print(f"clear 'every year >= {pct(level)} and worst year-offset cell >= -20%': {n}")
    print(f"busiest week anywhere in the search: {max(e['busiest'] for e in table.values())}")

    print("\n## What each switch does, averaged over every parameter set that shares the value")
    print("| switch | value | 2022 | 2023 | 2024 | 2025 | 2026 | worst year | compound rate | sets with no losing year |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    dims = [("market average", 8, REGIME), ("stock average", 7, TREND), ("names held", 3, TOP_N), ("hold band (x top_n)", 4, HOLD_MULT)]
    for name, idx, values in dims:
        for v in values:
            es = [e for k, e in table.items() if k[idx] == v]
            cells = " | ".join(pct(statistics.mean(e["year"][y] for e in es)) for y in SELECT_YEARS)
            print(f"| {name} | {v or 'off'} | {cells} | {pct(statistics.mean(e['min_year'] for e in es))} | {pct(statistics.mean(e['rate'] for e in es))} | {sum(e['min_year'] >= 0 for e in es)} of {len(es)} |")
    for cad in CADENCES:
        es = [e for k, e in table.items() if (k[5], k[6]) == cad]
        cells = " | ".join(pct(statistics.mean(e["year"][y] for e in es)) for y in SELECT_YEARS)
        print(f"| cadence | {cad[0]}/{cad[1] or '-'} | {cells} | {pct(statistics.mean(e['min_year'] for e in es))} | {pct(statistics.mean(e['rate'] for e in es))} | {sum(e['min_year'] >= 0 for e in es)} of {len(es)} |")
    for sig in SIGNALS:
        es = [e for k, e in table.items() if k[:3] == sig]
        cells = " | ".join(pct(statistics.mean(e["year"][y] for e in es)) for y in SELECT_YEARS)
        name = "blend" if sig[0] == "blend" else f"L{sig[1]} S{sig[2]}"
        print(f"| ranking | {name} | {cells} | {pct(statistics.mean(e['min_year'] for e in es))} | {pct(statistics.mean(e['rate'] for e in es))} | {sum(e['min_year'] >= 0 for e in es)} of {len(es)} |")

    pick, info = choose(table)
    smooth = info["smooth"]
    print(f"\n## Selection: floor {pct(info['level'])} ({info['passers']} sets clear it) · neighbour share required {info['neighbour_fraction']:.2f} ({info['solid']} sets) · {info['near_ties']} within one point of the best smoothed rate")
    print("| # | parameter set | smoothed rate | own rate | worst year | worst cell | round trips / yr | mean max drawdown |")
    print("|---|---|---|---|---|---|---|---|")
    for i, k in enumerate(sorted(smooth, key=lambda k: -smooth[k])[:15], 1):
        e = table[k]
        mark = " ← chosen" if k == pick else ""
        print(f"| {i} | {label(k)}{mark} | {pct(math.expm1(smooth[k]))} | {pct(e['rate'])} | {pct(e['min_year'])} | {pct(e['worst_cell'])} | {e['trips_per_year']:.0f} | {statistics.mean(e['mdd']) * 100:.0f}% |")

    e = table[pick]
    print(f"\n## Chosen: {label(pick)}")
    print("| | " + " | ".join(str(y) for y in SELECT_YEARS) + " |")
    print("|---|" + "---|" * len(SELECT_YEARS))
    print("| mean of 3 offsets | " + " | ".join(pct(e["year"][y]) for y in SELECT_YEARS) + " |")
    for o, cell in sorted(e["cells"].items()):
        print(f"| offset {o} | " + " | ".join(pct(cell[y]) for y in SELECT_YEARS) + " |")
    near = [k for k in neighbours(pick)]
    print("\nneighbours of the choice (own rate, worst year): " + "; ".join(f"{pct(table[n]['rate'])}/{pct(table[n]['min_year'])}" for n in near))

    choice = {
        "strategy": "momentum_guard",
        "key": list(pick),
        "label": label(pick),
        "params": params(pick, 0),
        "selected_on_years": SELECT_YEARS,
        "floor": info["level"],
        "neighbour_fraction": info["neighbour_fraction"],
        "sets_clearing_floor": info["passers"],
        "near_ties": info["near_ties"],
        "smoothed_rate": math.expm1(smooth[pick]),
        "own_rate": e["rate"],
        "year_means": e["year"],
        "worst_cell": e["worst_cell"],
    }
    path = os.path.join(args.out, "guard_choice.json")
    json.dump(choice, open(path, "w"), indent=1)
    print(f"\nwrote {path}: {json.dumps(choice['params'])}")


# ---------------------------------------------------------------- check


def day(ts):
    return datetime.datetime.fromtimestamp(ts / 1000, datetime.UTC).date()


def cmd_check(args):
    choice_path = os.path.join(args.out, "guard_choice.json")
    if not os.path.exists(choice_path):
        sys.exit("refused: run `select` first; the holdout years are only looked at after the choice is written")
    choice = json.load(open(choice_path))
    k = tuple(choice["key"])
    symbols = pool(args.api, args.universe)
    offsets = OFFSETS[5][k[5]]
    all_years = HOLDOUT_YEARS + SELECT_YEARS
    go = lambda p, start, end, pool_=symbols, strategy="momentum_guard", **kw: run(args.api, pool_, strategy, p, start, end, holdout_ok=True, **kw)
    out = {"params": choice["params"], "label": choice["label"]}

    # 1. One continuous run per offset over everything: per-year returns, drawdown, fills, rolling 12 months.
    full = {o: go(params(k, o), HOLDOUT_START, END, detail=True) for o in offsets}
    per_offset = {o: yearly(r["metrics"]["monthly"]) for o, r in full.items()}
    out["continuous_by_offset"] = {o: {y: v[y] for y in all_years} for o, v in per_offset.items()}
    out["continuous_mean"] = {y: statistics.mean(v[y] for v in per_offset.values()) for y in all_years}
    out["continuous_worst_offset"] = {y: min(v[y] for v in per_offset.values()) for y in all_years}
    out["continuous_best_offset"] = {y: max(v[y] for v in per_offset.values()) for y in all_years}
    out["max_drawdown_by_offset"] = {o: r["metrics"]["max_drawdown"] for o, r in full.items()}
    fills = collections.Counter()
    for r in full.values():
        for d in r["days"]:
            fills[day(d["ts"]).year] += len(d["fills"])
    out["fills_per_year"] = {y: fills[y] / len(offsets) for y in all_years}
    out["busiest_week"] = max(r["metrics"]["max_trades_in_week"] for r in full.values())
    rolling = []
    for r in full.values():
        months = [m for m in r["metrics"]["monthly"] if m["month"] >= "2018-01"]
        for i in range(len(months) - 11):
            rolling.append((months[i]["month"], math.prod(1 + m["ret"] for m in months[i : i + 12]) - 1))
    values = sorted(v for _, v in rolling)
    out["rolling_12m"] = {
        "windows": len(values),
        "positive_share": sum(v > 0 for v in values) / len(values),
        "worst": values[0],
        "worst_start": min(rolling, key=lambda x: x[1])[0],
        "p10": values[len(values) // 10],
        "median": statistics.median(values),
        "best": values[-1],
    }

    # 2. The signal timeline from offset 0: when was the book in cash because of the market signal, and trend exits.
    r0 = full[offsets[0]]
    risk_off, trend_exits, in_cash = [], collections.Counter(), collections.Counter()
    for d in r0["days"]:
        y = day(d["ts"]).year
        if not d["positions"]:
            in_cash[y] += 1
        for f in d["fills"]:
            if "risk-off" in f["reason"]:
                risk_off.append(str(day(d["ts"])))
            if "day average" in f["reason"] and "risk-off" not in f["reason"] and f["side"] == "Sell":
                trend_exits[y] += 1
    out["signal_timeline_offset0"] = {
        "market_exit_days": sorted(set(risk_off)),
        "trend_exits_per_year": {y: trend_exits[y] for y in all_years},
        "sessions_fully_in_cash": {y: in_cash[y] for y in all_years},
    }

    # 3. A fresh 100k on the first session of each year, the way the owner reads 2026.
    fresh = {}
    for y in all_years:
        rs = {o: go(params(k, o), f"{y}-01-01", f"{y}-12-31", detail=True) for o in offsets}
        r = rs[offsets[0]]
        pnl = collections.Counter()
        for t in r["trades"]:
            pnl[t["symbol"]] += t["pnl"]
        best = max(pnl, key=pnl.get) if pnl else None
        without = go(params(k, offsets[0]), f"{y}-01-01", f"{y}-12-31", pool_=[s for s in symbols if s != best])["metrics"]["total_return"] if best else None
        costly = go(params(k, offsets[0]), f"{y}-01-01", f"{y}-12-31", fee_bps=15, slippage_bps=15)["metrics"]["total_return"]
        fresh[y] = {
            "by_offset": {o: x["metrics"]["total_return"] for o, x in rs.items()},
            "max_drawdown": r["metrics"]["max_drawdown"],
            "fills": sum(len(d["fills"]) for d in r["days"]),
            "best_name": best,
            "best_name_pnl": pnl[best] if best else 0.0,
            "without_best_name": without,
            "costs_x3": costly,
            "top_names": [[s, v] for s, v in pnl.most_common(3)],
            "worst_names": [[s, v] for s, v in sorted(pnl.items(), key=lambda kv: kv[1])[:2]],
        }
    out["fresh_start"] = fresh

    # 4. References on the same years: SPY, the pool held equally, the first version, the 2026-tuned set.
    ew = go({"rebalance_days": 21, "gross": 1.0}, HOLDOUT_START, END, strategy="equal_weight", max_trades_per_week=None, min_trade_pct=0.0)["metrics"]
    out["spy"] = {y: v for y, v in yearly(ew["monthly"], "benchmark_ret").items() if y in all_years}
    out["equal_weight"] = {y: v for y, v in yearly(ew["monthly"]).items() if y in all_years}
    v1 = {"lookback": 252, "skip": 21, "top_n": 3, "hold_rank": 9, "rebalance_days": 5, "offset": 0, "regime_sma": 0, "min_dollar_volume_m": 20}
    tuned = {"lookback": 84, "skip": 21, "top_n": 1, "hold_rank": 3, "rebalance_days": 21, "offset": 0, "regime_sma": 0, "min_dollar_volume_m": 20}
    for name, p in (("first_version", v1), ("tuned_on_2026", tuned)):
        m = go(p, HOLDOUT_START, END, strategy="momentum_rotation")["metrics"]
        out[name] = {"years": {y: v for y, v in yearly(m["monthly"]).items() if y in all_years}, "max_drawdown": m["max_drawdown"]}

    json.dump(out, open(os.path.join(args.out, "guard_check.json"), "w"), indent=1)

    print(f"## {choice['label']}")
    print("| | " + " | ".join(("**" + str(y) + "**") if y in HOLDOUT_YEARS else str(y) for y in all_years) + " |")
    print("|---|" + "---|" * len(all_years))
    row = lambda name, series: print(f"| {name} | " + " | ".join(pct(series[y]) for y in all_years) + " |")
    row("chosen, mean of 5 offsets (continuous)", out["continuous_mean"])
    row("chosen, worst offset", out["continuous_worst_offset"])
    row("chosen, best offset", out["continuous_best_offset"])
    row("chosen, fresh 100k each Jan (offset 0)", {y: fresh[y]["by_offset"][offsets[0]] for y in all_years})
    row("... without that year's best name", {y: fresh[y]["without_best_name"] or 0.0 for y in all_years})
    row("... costs x3", {y: fresh[y]["costs_x3"] for y in all_years})
    row("first version (12-month, top 3, no signals)", out["first_version"]["years"])
    row("the set tuned on 2026 (one name, monthly)", out["tuned_on_2026"]["years"])
    row("the pool held equally", out["equal_weight"])
    row("SPY", out["spy"])
    print("(bold years were never used by the selection)")
    print("fills per year: " + ", ".join(f"{y}: {out['fills_per_year'][y]:.0f}" for y in all_years) + f" · busiest week {out['busiest_week']}")
    print("max drawdown by offset: " + ", ".join(f"{v * 100:.0f}%" for v in out["max_drawdown_by_offset"].values()) + f" · first version {out['first_version']['max_drawdown'] * 100:.0f}% · tuned-on-2026 {out['tuned_on_2026']['max_drawdown'] * 100:.0f}%")
    ro = out["rolling_12m"]
    print(f"rolling 12 months, 2018-2026, {ro['windows']} windows over 5 offsets: {ro['positive_share'] * 100:.0f}% positive · worst {pct(ro['worst'])} (starting {ro['worst_start']}) · 10th percentile {pct(ro['p10'])} · median {pct(ro['median'])} · best {pct(ro['best'])}")
    tl = out["signal_timeline_offset0"]
    print("market-signal exit days (offset 0): " + ", ".join(tl["market_exit_days"]))
    print("per-stock signal exits per year: " + ", ".join(f"{y}: {tl['trend_exits_per_year'][y]}" for y in all_years))
    print("sessions fully in cash per year: " + ", ".join(f"{y}: {tl['sessions_fully_in_cash'][y]}" for y in all_years))
    for y in all_years:
        f = fresh[y]
        print(f"{y}: drawdown {f['max_drawdown'] * 100:.0f}% · fills {f['fills']} · best {f['top_names']} · worst {f['worst_names']} · offsets " + " ".join(pct(v) for v in f["by_offset"].values()))
    print(f"wrote {os.path.join(args.out, 'guard_check.json')}")


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("step", choices=["search", "select", "check"])
    p.add_argument("--api", default="http://127.0.0.1:8097")
    p.add_argument("--universe", default="config/universe.csv")
    p.add_argument("--out", default="docs/research/data")
    args = p.parse_args()
    {"search": cmd_search, "select": cmd_select, "check": cmd_check}[args.step](args)


if __name__ == "__main__":
    main()
