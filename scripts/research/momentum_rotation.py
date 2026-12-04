#!/usr/bin/env python3
"""Research driver for the `momentum_rotation` strategy (#119). Standard library only.

Three steps, always in this order. `docs/research/momentum-rotation-2026.md` says why.

    dev     run the 108-combination grid x 5 rebalance offsets on 2017-07-03..2025-12-31
    select  score, smooth over neighbours, walk forward, pick one; writes frozen.json
    final   run 2026 ONCE with frozen.json (refuses to run a second time)

It talks to the read-only `web` binary, which reads bars from files and calls no model:

    PORT=8097 BAR_STORE=data/bars PORTFOLIO_STORE=/tmp/pf-research ./target/release/web
    python3 scripts/research/momentum_rotation.py dev    --api http://127.0.0.1:8097
    python3 scripts/research/momentum_rotation.py select
    python3 scripts/research/momentum_rotation.py final  --api http://127.0.0.1:8097

The guard that matters is in `run()`: outside `final`, a request whose end date reaches
2026 is refused, so no parameter can be chosen with the held-out year in view.
"""
import argparse
import concurrent.futures
import csv
import itertools
import json
import math
import os
import statistics
import sys
import urllib.error
import urllib.request

HELD_OUT_FROM = "2026-01-01"
DEV_START, DEV_END = "2017-07-03", "2025-12-31"
SCORE_YEARS = list(range(2018, 2026))  # eight full years; 2017 H2 is warm-up
WF_TEST_YEARS = list(range(2021, 2026))  # each chosen on 2018..T-1 only
FINAL_START, FINAL_END = "2026-01-01", "2026-12-31"

# The whole search space, fixed before looking at any result (section 5 of the doc).
GRID = {
    "lookback": [63, 126, 252],
    "skip": [0, 21],
    "top_n": [2, 3, 5],
    "hold_mult": [1, 2, 3],  # hold_rank = top_n * hold_mult
    "regime_sma": [0, 200],
}
DIMS = list(GRID)
OFFSETS = [0, 1, 2, 3, 4]  # which session of the 5-session cycle decides
FIXED = {"rebalance_days": 5, "min_dollar_volume_m": 20}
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
}
EQUAL_WEIGHT = {"rebalance_days": 21, "gross": 1.0}  # reference only: it ignores the trade cap
# 1/289 of the book is 0.35%, under the 0.5% order floor: with the floor on, the reference never trades.
EQUAL_WEIGHT_BOOK = {"max_trades_per_week": None, "min_trade_pct": 0.0}


def combos():
    return [dict(zip(DIMS, values)) for values in itertools.product(*GRID.values())]


def key(c):
    return tuple(c[d] for d in DIMS)


def strategy_params(c, offset):
    return {
        "lookback": c["lookback"],
        "skip": c["skip"],
        "top_n": c["top_n"],
        "hold_rank": c["top_n"] * c["hold_mult"],
        "regime_sma": c["regime_sma"],
        "offset": offset,
        **FIXED,
    }


def http(api, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(api + path, data=data, headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=300) as res:
            return json.load(res)
    except urllib.error.HTTPError as e:
        sys.exit(f"HTTP {e.code} from {path}: {e.read().decode()[:400]}")


def universe(api, csv_path):
    """The owner's list, minus the names the bar store has nothing for."""
    listed = [row["symbol"] for row in csv.DictReader(open(csv_path))]
    stored = {u["symbol"] for u in http(api, "/api/portfolio/universe")}
    return [s for s in listed if s in stored]


def run(api, symbols, strategy, params, start, end, final=False, **book):
    if not final and end >= HELD_OUT_FROM:
        sys.exit(f"refused: a dev run may not end after 2025-12-31 (asked for {end})")
    body = {"symbols": symbols, "strategy": strategy, "params": params, "start": start, "end": end, **BOOK, **book}
    return http(api, "/api/portfolio/run", body)


def yearly(monthly, field="ret"):
    """Compound calendar-month returns into calendar-year returns."""
    out = {}
    for m in monthly:
        if m[field] is None:
            continue
        y = int(m["month"][:4])
        out[y] = (1 + out.get(y, 0.0)) * (1 + m[field]) - 1
    return out


# ---------------------------------------------------------------- dev


def cmd_dev(args):
    symbols = universe(args.api, args.universe)
    print(f"{len(symbols)} symbols, {len(combos())} combinations x {len(OFFSETS)} offsets, {DEV_START}..{DEV_END}")

    def one(job):
        c, offset = job
        r = run(args.api, symbols, "momentum_rotation", strategy_params(c, offset), DEV_START, DEV_END)
        m = r["metrics"]
        return c, offset, yearly(m["monthly"]), m

    jobs = [(c, o) for c in combos() for o in OFFSETS]
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        results = list(pool.map(one, jobs))

    years = [2017] + SCORE_YEARS
    os.makedirs(args.out, exist_ok=True)
    with open(os.path.join(args.out, "dev_runs.csv"), "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(DIMS + ["offset"] + [f"y{y}" for y in years] + ["total_return", "max_drawdown", "turnover", "num_trades", "max_trades_in_week"])
        for c, offset, yr, m in results:
            w.writerow(
                [c[d] for d in DIMS]
                + [offset]
                + [f"{yr.get(y, 0.0):.6f}" for y in years]
                + [f"{m['total_return']:.6f}", f"{m['max_drawdown']:.6f}", f"{m['turnover']:.3f}", m["num_trades"], m["max_trades_in_week"]]
            )
    busiest = max(m["max_trades_in_week"] for _, _, _, m in results)
    print(f"busiest week across all {len(results)} runs: {busiest} fills (cap {BOOK['max_trades_per_week']})")
    assert busiest <= BOOK["max_trades_per_week"], "the weekly cap was broken in a dev run"

    ew = run(args.api, symbols, "equal_weight", EQUAL_WEIGHT, DEV_START, DEV_END, **EQUAL_WEIGHT_BOOK)
    assert ew["metrics"]["num_trades"] > 0, "the equal-weight reference did not trade"
    bench = {
        "symbols": len(symbols),
        "equal_weight": yearly(ew["metrics"]["monthly"]),
        "spy": yearly(ew["metrics"]["monthly"], "benchmark_ret"),
    }
    json.dump(bench, open(os.path.join(args.out, "dev_bench.json"), "w"), indent=1)
    print("wrote dev_runs.csv and dev_bench.json")


# ---------------------------------------------------------------- select


def load_dev(out):
    """combo key -> {'years': {y: mean over offsets}, 'by_offset': {o: {y: r}}, 'turnover', 'mdd'}."""
    table = {}
    for row in csv.DictReader(open(os.path.join(out, "dev_runs.csv"))):
        k = tuple(int(row[d]) for d in DIMS)
        e = table.setdefault(k, {"by_offset": {}, "turnover": [], "mdd": [], "busiest": 0})
        e["by_offset"][int(row["offset"])] = {y: float(row[f"y{y}"]) for y in SCORE_YEARS}
        e["turnover"].append(float(row["turnover"]))
        e["mdd"].append(float(row["max_drawdown"]))
        e["busiest"] = max(e["busiest"], int(row["max_trades_in_week"]))
    for e in table.values():
        assert sorted(e["by_offset"]) == OFFSETS, "a combination is missing an offset"
        e["years"] = {y: statistics.mean(e["by_offset"][o][y] for o in OFFSETS) for y in SCORE_YEARS}
    assert len(table) == len(combos()), "dev_runs.csv does not cover the grid"
    return table


def cagr(table, k, years):
    """Geometric mean of the yearly returns: the compound annual rate over `years`."""
    return math.exp(statistics.mean(math.log1p(max(table[k]["years"][y], -0.999)) for y in years)) - 1


def neighbours(k):
    """Combinations one grid step away in exactly one parameter."""
    out = []
    for i, d in enumerate(DIMS):
        values = GRID[d]
        at = values.index(k[i])
        for j in (at - 1, at + 1):
            if 0 <= j < len(values):
                out.append(k[:i] + (values[j],) + k[i + 1 :])
    return out


def smooth(table, k, years):
    """Mean log-growth of a combination and its neighbours: a plateau scores high, a lone spike does not."""
    return statistics.mean(math.log1p(cagr(table, n, years)) for n in [k] + neighbours(k))


def choose(table, years):
    return max(sorted(table), key=lambda k: smooth(table, k, years))


def label(k):
    c = dict(zip(DIMS, k))
    return f"L{c['lookback']} S{c['skip']} N{c['top_n']} H{c['top_n'] * c['hold_mult']} R{c['regime_sma']}"


def pct(x):
    return f"{x * 100:+.1f}%"


def cmd_select(args):
    table = load_dev(args.out)
    bench = json.load(open(os.path.join(args.out, "dev_bench.json")))
    ew = {int(y): r for y, r in bench["equal_weight"].items()}
    spy = {int(y): r for y, r in bench["spy"].items()}
    keys = sorted(table)

    print("\n## Family on 2018-2025 (compound annual rate, mean of 5 offsets)")
    scores = sorted((cagr(table, k, SCORE_YEARS) for k in keys))
    print(f"min {pct(scores[0])} · median {pct(statistics.median(scores))} · max {pct(scores[-1])}")
    geo = lambda series: math.exp(statistics.mean(math.log1p(series[y]) for y in SCORE_YEARS)) - 1
    print(f"equal weight of the universe {pct(geo(ew))} · SPY {pct(geo(spy))}")

    print("\n## Marginal means (average compound annual rate of all combinations sharing a value)")
    for i, d in enumerate(DIMS):
        cells = [f"{v}: {pct(statistics.mean(cagr(table, k, SCORE_YEARS) for k in keys if k[i] == v))}" for v in GRID[d]]
        print(f"| {d} | " + " | ".join(cells) + " |")

    print("\n## Walk-forward: chosen on 2018..T-1 only, measured in T")
    print("| T | chosen | chosen in T (5-offset mean) | offset 0 only | grid median that year | equal weight | SPY |")
    print("|---|---|---|---|---|---|---|")
    wf = []
    for t in WF_TEST_YEARS:
        train = [y for y in SCORE_YEARS if y < t]
        k = choose(table, train)
        row = {
            "year": t,
            "chosen": label(k),
            "chosen_ret": table[k]["years"][t],
            "chosen_ret_offset0": table[k]["by_offset"][0][t],
            "family_median": statistics.median(table[x]["years"][t] for x in keys),
            "equal_weight": ew[t],
            "spy": spy[t],
        }
        wf.append(row)
        print(f"| {t} | {row['chosen']} | {pct(row['chosen_ret'])} | {pct(row['chosen_ret_offset0'])} | {pct(row['family_median'])} | {pct(row['equal_weight'])} | {pct(row['spy'])} |")
    comp = lambda name: math.exp(statistics.mean(math.log1p(max(r[name], -0.999)) for r in wf)) - 1
    print(f"| compound | | {pct(comp('chosen_ret'))} | {pct(comp('chosen_ret_offset0'))} | {pct(comp('family_median'))} | {pct(comp('equal_weight'))} | {pct(comp('spy'))} |")

    print("\n## Top 10 by smoothed score on 2018-2025")
    print("| rank | combination | smoothed | own rate | worst year | mean max drawdown | turnover / yr |")
    print("|---|---|---|---|---|---|---|")
    ranked = sorted(keys, key=lambda k: -smooth(table, k, SCORE_YEARS))
    span = len(SCORE_YEARS) + 0.5
    for i, k in enumerate(ranked[:10], 1):
        e = table[k]
        print(
            f"| {i} | {label(k)} | {pct(math.expm1(smooth(table, k, SCORE_YEARS)))} | {pct(cagr(table, k, SCORE_YEARS))} | "
            f"{pct(min(e['years'].values()))} | {statistics.mean(e['mdd']) * 100:.0f}% | {statistics.mean(e['turnover']) / span:.1f}x |"
        )

    best = choose(table, SCORE_YEARS)
    assert best == ranked[0]
    c = dict(zip(DIMS, best))
    raw_rank = sorted(keys, key=lambda k: -cagr(table, k, SCORE_YEARS)).index(best) + 1
    print(f"\n## Chosen: {label(best)} (raw rank {raw_rank} of {len(keys)})")
    print("| year | " + " | ".join(str(y) for y in SCORE_YEARS) + " |")
    print("|---|" + "---|" * len(SCORE_YEARS))
    print("| chosen | " + " | ".join(pct(table[best]["years"][y]) for y in SCORE_YEARS) + " |")
    print("| grid median that year | " + " | ".join(pct(statistics.median(table[x]["years"][y] for x in keys)) for y in SCORE_YEARS) + " |")
    print("| equal weight | " + " | ".join(pct(ew[y]) for y in SCORE_YEARS) + " |")
    print("| SPY | " + " | ".join(pct(spy[y]) for y in SCORE_YEARS) + " |")

    frozen = {
        "strategy": "momentum_rotation",
        "params": strategy_params(c, 0),
        "combination": c,
        "book": BOOK,
        "window": [FINAL_START, FINAL_END],
        "selected_on_years": SCORE_YEARS,
        "dev_compound_annual_rate": cagr(table, best, SCORE_YEARS),
        "dev_smoothed_rate": math.expm1(smooth(table, best, SCORE_YEARS)),
        "dev_raw_rank": raw_rank,
        "walk_forward": wf,
    }
    path = os.path.join(args.out, "frozen.json")
    json.dump(frozen, open(path, "w"), indent=1)
    print(f"\nwrote {path}: {json.dumps(frozen['params'])}")


# ---------------------------------------------------------------- final


def cmd_final(args):
    out = os.path.join(args.out, "final.json")
    if os.path.exists(out):
        sys.exit(f"refused: {out} exists. 2026 is run once; nothing is tuned after it.")
    frozen = json.load(open(os.path.join(args.out, "frozen.json")))
    symbols = universe(args.api, args.universe)
    go = lambda strategy, params, **book: run(args.api, symbols, strategy, params, FINAL_START, FINAL_END, final=True, **book)

    primary = go(frozen["strategy"], frozen["params"])
    if args.save_run:
        json.dump(primary, open(args.save_run, "w"))
    m = primary["metrics"]
    c = frozen["combination"]

    offsets = {o: go(frozen["strategy"], strategy_params(c, o))["metrics"]["total_return"] for o in OFFSETS[1:]}
    costly = go(frozen["strategy"], frozen["params"], fee_bps=15, slippage_bps=15)["metrics"]["total_return"]
    ew = go("equal_weight", EQUAL_WEIGHT, **EQUAL_WEIGHT_BOOK)["metrics"]
    assert ew["num_trades"] > 0, "the equal-weight reference did not trade"

    def family(k):
        r = go("momentum_rotation", strategy_params(dict(zip(DIMS, k)), 0))["metrics"]
        return r["total_return"], r["max_trades_in_week"]

    keys = [key(x) for x in combos()]
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        fam = list(pool.map(family, keys))
    returns = sorted(r for r, _ in fam)
    rank = 1 + sum(1 for r in returns if r > m["total_return"])
    by_combination = {label(k): r for k, (r, _) in zip(keys, fam)}
    # The primary's neighbours: the plateau it was chosen from. Read P against these.
    plateau = {label(k): by_combination[label(k)] for k in neighbours(key(c))}

    result = {
        "window": [primary["config"]["window_start"], primary["config"]["window_end"]],
        "symbols": len(symbols),
        "skipped_symbols": primary["config"]["skipped_symbols"],
        "params": frozen["params"],
        "primary": {
            "total_return": m["total_return"],
            "max_drawdown": m["max_drawdown"],
            "sharpe": m["sharpe"],
            "closed_lots": m["num_trades"],
            "fills": sum(len(d["fills"]) for d in primary["days"]),
            "total_fees": m["total_fees"],
            "turnover": m["turnover"],
            "max_trades_in_week": m["max_trades_in_week"],
            "monthly": m["monthly"],
            "final_equity": primary["days"][-1]["equity"],
            "run_id": primary["run_id"],
        },
        "s1_other_offsets": offsets,
        "s2_costs_x3": costly,
        "s3_spy": m["benchmark_return"],
        "s3_equal_weight": ew["total_return"],
        "s4_family": {
            "n": len(returns),
            "min": returns[0],
            "median": statistics.median(returns),
            "max": returns[-1],
            "primary_rank": rank,
            "busiest_week_any": max(b for _, b in fam),
            "neighbours_of_primary": plateau,
            "by_combination": by_combination,
        },
    }
    json.dump(result, open(out, "w"), indent=1)
    p = result["primary"]
    print(f"2026 primary: {pct(p['total_return'])}  max drawdown {p['max_drawdown'] * 100:.1f}%  fills {p['fills']}  busiest week {p['max_trades_in_week']}")
    print(f"other offsets: {', '.join(f'{o}: {pct(r)}' for o, r in offsets.items())} · costs x3: {pct(costly)}")
    print(f"SPY {pct(result['s3_spy'])} · equal weight {pct(result['s3_equal_weight'])}")
    f = result["s4_family"]
    print(f"grid of {f['n']}: min {pct(f['min'])} median {pct(f['median'])} max {pct(f['max'])} · primary ranks {f['primary_rank']}")
    print("neighbours of the primary: " + ", ".join(f"{k}: {pct(v)}" for k, v in plateau.items()))
    print(f"wrote {out}")


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("step", choices=["dev", "select", "final"])
    p.add_argument("--api", default="http://127.0.0.1:8097")
    p.add_argument("--universe", default="config/universe.csv")
    p.add_argument("--out", default="docs/research/data")
    p.add_argument("--save-run", help="final only: also write the primary run's full JSON here")
    args = p.parse_args()
    {"dev": cmd_dev, "select": cmd_select, "final": cmd_final}[args.step](args)


if __name__ == "__main__":
    main()
