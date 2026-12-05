#!/usr/bin/env python3
"""Search, selection and checks for the `momentum_guard` strategy (#121). Standard library only.

`docs/research/momentum-guard.md` is the plan this implements. Two rounds:

    search1 / select1   round 1 (sections 5 and 7): 5940 parameter sets x 3 rebalance offsets, single books.
                        Its choice had both signals off and a 64% drawdown; kept for the record.
    search2 / select2   round 2 (section 8): 720 sets, each a four-sleeve book with an optional volatility
                        target; a set must have no losing year AND a drawdown within 50%.
    check               the round-2 choice on 2018-2021 (never used by any selection), rolling 12 months,
                        fresh start each year, leave-the-best-name-out, costs x3, random 70% pools, the
                        volatility dial and the sleeves ablation.

It talks to the read-only `web` binary:

    PORT=8097 BAR_STORE=data/bars PORTFOLIO_STORE=/tmp/pf-guard ./target/release/web
    python3 scripts/research/momentum_guard.py search2 --api http://127.0.0.1:8097
    python3 scripts/research/momentum_guard.py select2
    python3 scripts/research/momentum_guard.py check   --api http://127.0.0.1:8097

`run()` refuses any window that starts before the search window unless the caller is `check`, and `check`
refuses to run before `select2` has written its choice: 2018-2021 cannot leak into a selection by accident.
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
import random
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


# ================================================================ round 2 (section 8 of the plan)

SIGNALS2 = [("blend", 0, 0), ("single", 126, 0), ("single", 126, 21), ("single", 252, 0), ("single", 252, 21)]
LOOKBACKS2 = [126, 252]
TOP_N2 = [2, 3, 5]
VOL2 = [0, 40, 50, 60]  # the volatility target; 0 = off
TREND2 = [0, 100]
REGIME2 = [0, 200]
CADENCE2 = {"rebalance_days": 20, "risk_days": 5, "sleeves": 4}
FIELDS2 = ["kind", "lookback", "skip", "top_n", "hold_mult", "vol", "trend", "regime"]
DRAWDOWN_CAP = 0.50
BOOK2 = dict(BOOK, max_trades_per_week=None)  # the owner lifted the weekly limit; the busiest week is reported


def keys2():
    return [(kind, L, S, n, h, v, t, r) for (kind, L, S), n, h, v, t, r in itertools.product(SIGNALS2, TOP_N2, HOLD_MULT, VOL2, TREND2, REGIME2)]


def params2(k, offset=0, sleeves=None):
    kind, L, S, n, h, vol, trend, regime = k
    return {
        "blend": 1 if kind == "blend" else 0,
        "lookback": L or 126,
        "skip": S if kind == "single" else 21,
        "top_n": n,
        "hold_rank": n * h,
        "rebalance_days": CADENCE2["rebalance_days"],
        "risk_days": CADENCE2["risk_days"],
        "offset": offset,
        "sleeves": CADENCE2["sleeves"] if sleeves is None else sleeves,
        "vol_target_pct": vol,
        "trend_sma": trend,
        "regime_sma": regime,
        "min_dollar_volume_m": 20,
    }


def label2(k):
    kind, L, S, n, h, vol, trend, regime = k
    rank = "blend" if kind == "blend" else f"L{L} S{S}"
    return f"{rank} · top {n}, hold to {n * h} · vol target {vol or 'off'} · stock avg {trend or 'off'} · market avg {regime or 'off'}"


def run2(api, symbols, p, start, end, holdout_ok=False, detail=False, **book):
    return run(api, symbols, "momentum_guard", p, start, end, holdout_ok=holdout_ok, detail=detail, **dict(BOOK2, **book))


def cmd_search2(args):
    symbols = pool(args.api, args.universe)
    ks = keys2()
    print(f"{len(symbols)} symbols · {len(ks)} parameter sets, each a {CADENCE2['sleeves']}-sleeve book · {SEARCH_START}..{END}")

    def one(k):
        m = run2(args.api, symbols, params2(k), SEARCH_START, END)["metrics"]
        yr = yearly(m["monthly"])
        return list(k) + [f"{yr.get(y, 0.0):.6f}" for y in SELECT_YEARS] + [f"{m['max_drawdown']:.6f}", f"{m['turnover']:.3f}", m["fills"], m["max_trades_in_week"]]

    path = os.path.join(args.out, "guard_search2.csv")
    with concurrent.futures.ThreadPoolExecutor(3) as ex, open(path, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(FIELDS2 + [f"y{y}" for y in SELECT_YEARS] + ["max_drawdown", "turnover", "fills", "busiest_week"])
        for i, row in enumerate(ex.map(one, ks), 1):
            w.writerow(row)
            if i % 180 == 0:
                print(f"  {i}/{len(ks)}", flush=True)
    print(f"wrote {path}")


def load2(out):
    table = {}
    for row in csv.DictReader(open(os.path.join(out, "guard_search2.csv"))):
        k = (row["kind"],) + tuple(int(row[f]) for f in FIELDS2[1:])
        year = {y: float(row[f"y{y}"]) for y in SELECT_YEARS}
        table[k] = {
            "year": year,
            "min_year": min(year.values()),
            "rate": geo(year.values()),
            "mdd": float(row["max_drawdown"]),
            "fills_per_year": int(row["fills"]) / 5.4,
            "busiest": int(row["busiest_week"]),
        }
    assert set(table) == set(keys2()), "guard_search2.csv does not cover the round-2 space"
    return table


def neighbours2(k):
    kind, L, S, n, h, vol, trend, regime = k
    out = []
    if kind == "single":
        out += [(kind, x, S, n, h, vol, trend, regime) for x in step(LOOKBACKS2, L)]
        out.append((kind, L, 21 - S, n, h, vol, trend, regime))
    out += [(kind, L, S, x, h, vol, trend, regime) for x in step(TOP_N2, n)]
    out += [(kind, L, S, n, x, vol, trend, regime) for x in step(HOLD_MULT, h)]
    out += [(kind, L, S, n, h, x, trend, regime) for x in step(VOL2, vol)]
    out += [(kind, L, S, n, h, vol, x, regime) for x in step(TREND2, trend)]
    out += [(kind, L, S, n, h, vol, trend, x) for x in step(REGIME2, regime)]
    return out


def choose2(table):
    """Section 8 of the plan, as written."""
    for level in (0.0, -0.05, -0.10):
        passers = {k for k, e in table.items() if e["min_year"] >= level and e["mdd"] <= DRAWDOWN_CAP}
        if passers:
            break
    else:
        sys.exit("no parameter set clears even the -10% floor with a drawdown within the cap")
    for fraction in (2 / 3, 1 / 2, 0.0):
        solid = [k for k in passers if sum(n in passers for n in neighbours2(k)) >= fraction * len(neighbours2(k))]
        if solid:
            break
    smooth = {k: statistics.mean(math.log1p(table[n]["rate"]) for n in [k] + neighbours2(k)) for k in solid}
    best = max(smooth.values())
    near = [k for k in solid if math.expm1(best) - math.expm1(smooth[k]) < 0.01]
    pick = min(near, key=lambda k: (table[k]["fills_per_year"], -smooth[k], k))
    return pick, {"level": level, "passers": len(passers), "neighbour_fraction": fraction, "solid": len(solid), "near_ties": len(near), "smooth": smooth}


def cmd_select2(args):
    table = load2(args.out)
    es = list(table.values())
    print(f"{len(table)} parameter sets (four-sleeve books), years {SELECT_YEARS[0]}-{SELECT_YEARS[-1]}")
    print(f"compound annual rate: min {pct(min(e['rate'] for e in es))} · median {pct(statistics.median(e['rate'] for e in es))} · max {pct(max(e['rate'] for e in es))}")
    print(f"max drawdown: min {min(e['mdd'] for e in es) * 100:.0f}% · median {statistics.median(e['mdd'] for e in es) * 100:.0f}% · max {max(e['mdd'] for e in es) * 100:.0f}%")
    for level in (0.0, -0.05, -0.10):
        print(f"every year >= {pct(level)}: {sum(e['min_year'] >= level for e in es)} sets · and drawdown <= {DRAWDOWN_CAP * 100:.0f}%: {sum(e['min_year'] >= level and e['mdd'] <= DRAWDOWN_CAP for e in es)}")
    print(f"busiest week anywhere: {max(e['busiest'] for e in es)} fills")

    print("\n## What each switch does, averaged over every parameter set that shares the value")
    print("| switch | value | 2022 | 2023 | 2024 | 2025 | 2026 | worst year | compound rate | max drawdown | fills / yr | no losing year and dd <= 50% |")
    print("|---|---|---|---|---|---|---|---|---|---|---|---|")
    dims = [("vol target", 5, VOL2), ("stock average", 6, TREND2), ("market average", 7, REGIME2), ("names held", 3, TOP_N2), ("hold band (x top_n)", 4, HOLD_MULT)]

    def line(name, value, group):
        cells = " | ".join(pct(statistics.mean(e["year"][y] for e in group)) for y in SELECT_YEARS)
        ok = sum(e["min_year"] >= 0 and e["mdd"] <= DRAWDOWN_CAP for e in group)
        print(f"| {name} | {value} | {cells} | {pct(statistics.mean(e['min_year'] for e in group))} | {pct(statistics.mean(e['rate'] for e in group))} | {statistics.mean(e['mdd'] for e in group) * 100:.0f}% | {statistics.mean(e['fills_per_year'] for e in group):.0f} | {ok} of {len(group)} |")

    for name, idx, values in dims:
        for v in values:
            line(name, v or "off", [e for k, e in table.items() if k[idx] == v])
    for sig in SIGNALS2:
        line("ranking", "blend" if sig[0] == "blend" else f"L{sig[1]} S{sig[2]}", [e for k, e in table.items() if k[:3] == sig])

    pick, info = choose2(table)
    smooth = info["smooth"]
    print(f"\n## Selection: floor {pct(info['level'])} with drawdown <= {DRAWDOWN_CAP * 100:.0f}% ({info['passers']} sets) · neighbour share required {info['neighbour_fraction']:.2f} ({info['solid']} sets) · {info['near_ties']} within one point of the best smoothed rate")
    print("| # | parameter set | smoothed rate | own rate | worst year | max drawdown | fills / yr |")
    print("|---|---|---|---|---|---|---|")
    for i, k in enumerate(sorted(smooth, key=lambda k: -smooth[k])[:15], 1):
        e = table[k]
        mark = " ← chosen" if k == pick else ""
        print(f"| {i} | {label2(k)}{mark} | {pct(math.expm1(smooth[k]))} | {pct(e['rate'])} | {pct(e['min_year'])} | {e['mdd'] * 100:.0f}% | {e['fills_per_year']:.0f} |")

    e = table[pick]
    print(f"\n## Chosen: {label2(pick)}")
    print("| volatility target | " + " | ".join(str(y) for y in SELECT_YEARS) + " | compound rate | max drawdown | fills / yr |")
    print("|---|" + "---|" * (len(SELECT_YEARS) + 3))
    for v in VOL2:
        d = table[pick[:5] + (v,) + pick[6:]]
        mark = " (chosen)" if v == pick[5] else ""
        print(f"| {v or 'off'}{mark} | " + " | ".join(pct(d["year"][y]) for y in SELECT_YEARS) + f" | {pct(d['rate'])} | {d['mdd'] * 100:.0f}% | {d['fills_per_year']:.0f} |")
    print("neighbours of the choice (rate / worst year / drawdown): " + "; ".join(f"{pct(table[n]['rate'])} / {pct(table[n]['min_year'])} / {table[n]['mdd'] * 100:.0f}%" for n in neighbours2(pick)))

    choice = {
        "strategy": "momentum_guard",
        "key": list(pick),
        "label": label2(pick),
        "params": params2(pick),
        "selected_on_years": SELECT_YEARS,
        "floor": info["level"],
        "drawdown_cap": DRAWDOWN_CAP,
        "neighbour_fraction": info["neighbour_fraction"],
        "sets_clearing": info["passers"],
        "near_ties": info["near_ties"],
        "smoothed_rate": math.expm1(smooth[pick]),
        "own_rate": e["rate"],
        "year": e["year"],
        "max_drawdown": e["mdd"],
    }
    path = os.path.join(args.out, "guard_choice2.json")
    json.dump(choice, open(path, "w"), indent=1)
    print(f"\nwrote {path}: {json.dumps(choice['params'])}")


# ---------------------------------------------------------------- check (the round-2 choice)


def day(ts):
    return datetime.datetime.fromtimestamp(ts / 1000, datetime.UTC).date()


def drawdown(equities):
    peak, worst = 0.0, 0.0
    for e in equities:
        peak = max(peak, e)
        worst = max(worst, 1 - e / peak)
    return worst


def cmd_check(args):
    choice_path = os.path.join(args.out, "guard_choice2.json")
    if not os.path.exists(choice_path):
        sys.exit("refused: run `select2` first; the holdout years are only looked at after the choice is written")
    choice = json.load(open(choice_path))
    k = tuple(choice["key"])
    symbols = pool(args.api, args.universe)
    all_years = HOLDOUT_YEARS + SELECT_YEARS
    go = lambda p, start=HOLDOUT_START, end=END, pool_=symbols, **kw: run2(args.api, pool_, p, start, end, holdout_ok=True, **kw)
    series = lambda r: {y: v for y, v in yearly(r["metrics"]["monthly"]).items() if y in all_years}
    out = {"params": choice["params"], "label": choice["label"]}

    # 1. The book itself, one continuous run 2017-07..2026-12, for five base offsets (which weekday decides).
    full = {o: go(params2(k, offset=o), detail=True) for o in range(5)}
    by_offset = {o: series(r) for o, r in full.items()}
    out["book_by_offset"] = by_offset
    out["book_mean"] = {y: statistics.mean(v[y] for v in by_offset.values()) for y in all_years}
    out["book_worst_offset"] = {y: min(v[y] for v in by_offset.values()) for y in all_years}
    out["book_best_offset"] = {y: max(v[y] for v in by_offset.values()) for y in all_years}
    out["max_drawdown_by_offset"] = {o: r["metrics"]["max_drawdown"] for o, r in full.items()}
    r0 = full[0]
    by_year_days = collections.defaultdict(list)
    for d in r0["days"]:
        by_year_days[day(d["ts"]).year].append(d)
    out["in_year_drawdown"] = {y: drawdown([d["equity"] for d in by_year_days[y]]) for y in all_years}
    out["fills_per_year"] = {y: sum(len(d["fills"]) for d in by_year_days[y]) for y in all_years}
    out["busiest_week"] = r0["metrics"]["max_trades_in_week"]
    out["exposure"] = {
        y: {
            "mean": statistics.mean(d["gross_exposure"] for d in by_year_days[y]),
            "min": min(d["gross_exposure"] for d in by_year_days[y]),
            "share_of_days_below_60pct": sum(d["gross_exposure"] < 0.6 for d in by_year_days[y]) / len(by_year_days[y]),
            "mean_names": statistics.mean(len(d["positions"]) for d in by_year_days[y]),
        }
        for y in all_years
    }
    cut = [(str(day(d["ts"])), d["gross_exposure"]) for d in r0["days"] if any("vol target" in f["reason"] and f["side"] == "Sell" for f in d["fills"])]
    out["vol_target_sell_days"] = len(cut)
    out["vol_target_first_sell_day_per_year"] = {y: next((c[0] for c in cut if c[0].startswith(str(y))), None) for y in all_years}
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

    # 2. A fresh 100k on the first session of each year, the way the owner reads a year.
    fresh = {}
    for y in all_years:
        r = go(params2(k), f"{y}-01-01", f"{y}-12-31", detail=True)
        pnl = collections.Counter()
        for t in r["trades"]:
            pnl[t["symbol"]] += t["pnl"]
        best = max(pnl, key=pnl.get) if pnl else None
        fresh[y] = {
            "ret": r["metrics"]["total_return"],
            "max_drawdown": r["metrics"]["max_drawdown"],
            "fills": r["metrics"]["fills"],
            "top_names": [[s, round(v)] for s, v in pnl.most_common(3)],
            "worst_names": [[s, round(v)] for s, v in sorted(pnl.items(), key=lambda kv: kv[1])[:2]],
            "without_best_name": go(params2(k), f"{y}-01-01", f"{y}-12-31", pool_=[s for s in symbols if s != best])["metrics"]["total_return"] if best else None,
            "costs_x3": go(params2(k), f"{y}-01-01", f"{y}-12-31", fee_bps=15, slippage_bps=15)["metrics"]["total_return"],
        }
    out["fresh_start"] = fresh

    # 3. Twenty random pools of 70% of the names: does the result hang on a few of them?
    subsets = []
    for seed in range(20):
        rng = random.Random(seed)
        sub = sorted(rng.sample(symbols, int(len(symbols) * 0.7)))
        if k[7] and "SPY" not in sub:
            sub.append("SPY")
        r = go(params2(k), pool_=sub)
        subsets.append({"seed": seed, "years": series(r), "max_drawdown": r["metrics"]["max_drawdown"]})
    out["random_pools"] = subsets

    # 4. The dial (volatility target) and the sleeves ablation, same other parameters.
    out["dial"] = {}
    for v in VOL2:
        r = go(params2(k[:5] + (v,) + k[6:]))
        out["dial"][v] = {"years": series(r), "max_drawdown": r["metrics"]["max_drawdown"], "fills": r["metrics"]["fills"]}
    singles = {o: go(params2(k, offset=o, sleeves=1)) for o in (0, 5, 10, 15)}
    out["single_sleeves"] = {o: {"years": series(r), "max_drawdown": r["metrics"]["max_drawdown"]} for o, r in singles.items()}

    # 5. References on the same years.
    ew = run(args.api, symbols, "equal_weight", {"rebalance_days": 21, "gross": 1.0}, HOLDOUT_START, END, holdout_ok=True, max_trades_per_week=None, min_trade_pct=0.0)
    out["spy"] = {y: v for y, v in yearly(ew["metrics"]["monthly"], "benchmark_ret").items() if y in all_years}
    out["equal_weight"] = series(ew)
    out["equal_weight_max_drawdown"] = ew["metrics"]["max_drawdown"]
    v1 = {"lookback": 252, "skip": 21, "top_n": 3, "hold_rank": 9, "rebalance_days": 5, "offset": 0, "regime_sma": 0, "min_dollar_volume_m": 20}
    tuned = {"lookback": 84, "skip": 21, "top_n": 1, "hold_rank": 3, "rebalance_days": 21, "offset": 0, "regime_sma": 0, "min_dollar_volume_m": 20}
    for name, p in (("first_version", v1), ("tuned_on_2026", tuned)):
        r = run(args.api, symbols, "momentum_rotation", p, HOLDOUT_START, END, holdout_ok=True)
        out[name] = {"years": series(r), "max_drawdown": r["metrics"]["max_drawdown"]}

    json.dump(out, open(os.path.join(args.out, "guard_check.json"), "w"), indent=1)

    head = lambda: print("| | " + " | ".join(("**" + str(y) + "**") if y in HOLDOUT_YEARS else str(y) for y in all_years) + " |\n|---|" + "---|" * len(all_years))
    row = lambda name, s: print(f"| {name} | " + " | ".join(pct(s[y]) for y in all_years) + " |")
    print(f"## {choice['label']}  (bold years were never used by any selection)")
    head()
    row("the book, mean of 5 weekday offsets", out["book_mean"])
    row("worst offset", out["book_worst_offset"])
    row("best offset", out["book_best_offset"])
    row("fresh 100k each January", {y: fresh[y]["ret"] for y in all_years})
    row("... without that year's best name", {y: fresh[y]["without_best_name"] or 0.0 for y in all_years})
    row("... costs x3", {y: fresh[y]["costs_x3"] for y in all_years})
    row("worst drawdown inside the year", {y: -out["in_year_drawdown"][y] for y in all_years})
    row("random 70% pools: worst of 20", {y: min(s["years"][y] for s in subsets) for y in all_years})
    row("random 70% pools: median", {y: statistics.median(s["years"][y] for s in subsets) for y in all_years})
    for v in VOL2:
        row(f"dial: vol target {v or 'off'} (dd {out['dial'][v]['max_drawdown'] * 100:.0f}%)", out["dial"][v]["years"])
    row("one sleeve only: worst of the four", {y: min(s["years"][y] for s in out["single_sleeves"].values()) for y in all_years})
    row("one sleeve only: best of the four", {y: max(s["years"][y] for s in out["single_sleeves"].values()) for y in all_years})
    row("first version (12-month, top 3, no signals)", out["first_version"]["years"])
    row("the set tuned on 2026 (one name, monthly)", out["tuned_on_2026"]["years"])
    row("the pool held equally", out["equal_weight"])
    row("SPY", out["spy"])
    print("max drawdown 2017-07..2026-12 by offset: " + ", ".join(f"{v * 100:.0f}%" for v in out["max_drawdown_by_offset"].values())
          + f" · one sleeve {min(s['max_drawdown'] for s in out['single_sleeves'].values()) * 100:.0f}-{max(s['max_drawdown'] for s in out['single_sleeves'].values()) * 100:.0f}%"
          + f" · first version {out['first_version']['max_drawdown'] * 100:.0f}% · tuned-on-2026 {out['tuned_on_2026']['max_drawdown'] * 100:.0f}% · equal weight {out['equal_weight_max_drawdown'] * 100:.0f}%")
    print("random pools, max drawdown: " + f"{min(s['max_drawdown'] for s in subsets) * 100:.0f}% to {max(s['max_drawdown'] for s in subsets) * 100:.0f}%"
          + " · pools with a losing year: " + str(sum(any(s["years"][y] < 0 for y in all_years) for s in subsets)) + " of 20"
          + " · losing pool-years: " + str(sum(s["years"][y] < 0 for s in subsets for y in all_years)) + f" of {20 * len(all_years)}")
    print("fills per year: " + ", ".join(f"{y}: {out['fills_per_year'][y]}" for y in all_years) + f" · busiest week {out['busiest_week']}")
    print("exposure, mean (share of days under 60%): " + ", ".join(f"{y}: {out['exposure'][y]['mean'] * 100:.0f}% ({out['exposure'][y]['share_of_days_below_60pct'] * 100:.0f}%)" for y in all_years))
    ro = out["rolling_12m"]
    print(f"rolling 12 months, 2018-2026, {ro['windows']} windows over 5 offsets: {ro['positive_share'] * 100:.0f}% positive · worst {pct(ro['worst'])} (starting {ro['worst_start']}) · 10th percentile {pct(ro['p10'])} · median {pct(ro['median'])} · best {pct(ro['best'])}")
    for y in all_years:
        f = fresh[y]
        print(f"{y}: {pct(f['ret'])} · drawdown {f['max_drawdown'] * 100:.0f}% · fills {f['fills']} · best {f['top_names']} · worst {f['worst_names']}")
    print(f"wrote {os.path.join(args.out, 'guard_check.json')}")


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("step", choices=["search1", "select1", "search2", "select2", "check"])
    p.add_argument("--api", default="http://127.0.0.1:8097")
    p.add_argument("--universe", default="config/universe.csv")
    p.add_argument("--out", default="docs/research/data")
    args = p.parse_args()
    {"search1": cmd_search, "select1": cmd_select, "search2": cmd_search2, "select2": cmd_select2, "check": cmd_check}[args.step](args)


if __name__ == "__main__":
    main()
