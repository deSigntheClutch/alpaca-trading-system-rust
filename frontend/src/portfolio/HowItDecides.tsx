/**
 * "How it decides": the strategy's own steps (from the registry, so the text lives
 * next to the Rust that implements it) followed by what the engine does with the
 * weights, with this run's actual numbers filled in. The reason-text key at the
 * end decodes the strings shown in the day panel and the trade log.
 */
import type { PortfolioRunConfig } from '@/bindings/PortfolioRunConfig'
import type { StrategySpec } from '@/bindings/StrategySpec'

type Props = {
  spec: StrategySpec | undefined
  cfg: PortfolioRunConfig
}

export function HowItDecides({ spec, cfg }: Props) {
  const params = Object.entries(cfg.params)
    .map(([k, v]) => `${k} = ${v}`)
    .join(' · ')
  return (
    <div className="pane pf-how">
      <h3>
        {spec?.name ?? cfg.strategy} <span className="dim">{cfg.strategy}</span>
      </h3>
      {spec ? (
        <>
          <p>{spec.description}</p>
          <p className="dim">这次的参数：{params || '无'}</p>
          <h4>每个交易日收盘后，策略这样决定目标权重</h4>
          <ol>
            {spec.steps.map((s, i) => (
              <li key={i}>{s}</li>
            ))}
          </ol>
        </>
      ) : (
        <p className="hint">策略说明不可用（注册表里没有 {cfg.strategy}）。</p>
      )}
      <h4>然后 Rust 把权重变成订单（策略碰不到这一步）</h4>
      <ol>
        <li>目标股数 = 权重 × 当天净值 ÷ 当天收盘价；减去现有持仓就是要买或卖的数量。</li>
        <li>
          所有权重的绝对值之和超过 max gross {cfg.max_gross} 时，整个账本等比例缩小。
          {cfg.allow_short ? ' 允许做空：负权重保留。' : ' 不允许做空：负权重压成 0。'}
        </li>
        <li>
          变动金额小于净值的 {(cfg.min_trade_pct * 100).toFixed(2)}% 的单子跳过，避免为了一点漂移付手续费；清仓的单子永远不跳过。
        </li>
        <li>
          订单在<strong>第二天开盘价</strong>成交：买价上浮 {cfg.slippage_bps} bps，卖价下浮 {cfg.slippage_bps} bps，每边再付 {cfg.fee_bps} bps 手续费。决策只看得到当天及之前的数据，成交价是它没见过的价格。
        </li>
        {cfg.max_trades_per_week != null && (
          <li>
            每个自然周（周一到周日）最多成交 {cfg.max_trades_per_week} 笔，一笔成交算一次操作；超出的单子被丢弃：先保证平仓，再按策略给的顺序。本金分成几份时，这个上限对每一份单独计算。
          </li>
        )}
        <li>最后一天收盘决定的单子不成交（没有下一个开盘），在 notes 里注明。</li>
      </ol>
      {spec && (
        <p className="dim">
          <strong>reason 怎么读：</strong>
          {spec.reason_help}
        </p>
      )}
    </div>
  )
}
