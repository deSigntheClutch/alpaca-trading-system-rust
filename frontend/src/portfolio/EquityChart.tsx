'use client'

/**
 * Equity (solid), benchmark buy-and-hold (dashed), a dot on every day with fills,
 * and a vertical band on the cursor day.
 *
 * Two effects on purpose. The first builds the chart and is keyed on the run only,
 * so hovering (which changes the cursor many times a second) never tears down the
 * canvas. The second redraws just the markers and the band when the cursor moves.
 * Callbacks are read through refs for the same reason as in `Chart.tsx`: a new
 * closure from the parent must not force a rebuild.
 *
 * Loaded with `next/dynamic` + `ssr: false` by the page: lightweight-charts draws on
 * a <canvas> and cannot run in the build-time pre-render.
 */
import { useEffect, useRef } from 'react'
import {
  ColorType,
  LineStyle,
  createChart,
  type ISeriesApi,
  type SeriesMarker,
  type Time,
  type UTCTimestamp,
} from 'lightweight-charts'

import type { PortfolioDay } from '@/bindings/PortfolioDay'
import { ms } from './api'

type Props = {
  days: PortfolioDay[]
  startingCash: number
  benchmark: string | null
  /** Index into `days`. */
  cursor: number
  /** Crosshair moved onto day `i`. The page decides whether that moves the cursor. */
  onHover: (i: number) => void
  /** Day `i` clicked: the page pins or unpins there. */
  onClick: (i: number) => void
  /** Text stamped over the plot when the data is synthetic. */
  watermark?: string
}

const toSecs = (t: number) => (t / 1000) as UTCTimestamp

/** Six-figure equity reads better on the axis without cents. */
const WHOLE_DOLLARS = { type: 'price', precision: 0, minMove: 1 } as const

export function EquityChart({ days, startingCash, benchmark, cursor, onHover, onClick, watermark }: Props) {
  const el = useRef<HTMLDivElement>(null)
  const equityRef = useRef<ISeriesApi<'Line'> | null>(null)
  const cueRef = useRef<ISeriesApi<'Histogram'> | null>(null)
  const fillMarkersRef = useRef<SeriesMarker<Time>[]>([])

  const onHoverRef = useRef(onHover)
  const onClickRef = useRef(onClick)
  useEffect(() => {
    onHoverRef.current = onHover
    onClickRef.current = onClick
  }, [onHover, onClick])

  // Build once per run.
  useEffect(() => {
    const node = el.current
    if (!node || days.length === 0) return
    const chart = createChart(node, {
      height: 380,
      layout: { background: { type: ColorType.Solid, color: '#fff' }, textColor: '#333' },
      grid: { horzLines: { color: '#f0f0f0' }, vertLines: { color: '#f0f0f0' } },
      rightPriceScale: { borderColor: '#ccc' },
      timeScale: { borderColor: '#ccc' },
      crosshair: { mode: 1 }, // magnet: snaps to the equity point
    })

    // The band: a one-bar histogram on its own hidden scale pinned to [0, 1], so a
    // value of 1 fills the plot top to bottom. lightweight-charts v4 has no
    // vertical-line primitive; this is the usual way to draw one.
    const cue = chart.addHistogramSeries({
      priceScaleId: 'cue',
      color: 'rgba(41, 98, 255, 0.16)',
      lastValueVisible: false,
      priceLineVisible: false,
      autoscaleInfoProvider: () => ({ priceRange: { minValue: 0, maxValue: 1 } }),
    })
    chart.priceScale('cue').applyOptions({ scaleMargins: { top: 0, bottom: 0 } })

    const times = days.map((d) => toSecs(ms(d.ts)))
    if (days.some((d) => d.benchmark_equity != null)) {
      const bench = chart.addLineSeries({
        color: '#999',
        lineWidth: 1,
        lineStyle: LineStyle.Dashed,
        lastValueVisible: false,
        priceLineVisible: false,
        title: benchmark ?? 'benchmark',
        priceFormat: WHOLE_DOLLARS,
      })
      bench.setData(
        days.flatMap((d, i) => (d.benchmark_equity != null ? [{ time: times[i], value: d.benchmark_equity }] : [])),
      )
    }

    const equity = chart.addLineSeries({ color: '#2962FF', lineWidth: 2, priceLineVisible: false, title: 'equity', priceFormat: WHOLE_DOLLARS })
    equity.setData(days.map((d, i) => ({ time: times[i], value: d.equity })))
    equity.createPriceLine({
      price: startingCash,
      color: '#bbb',
      lineStyle: LineStyle.Dotted,
      lineWidth: 1,
      axisLabelVisible: true,
      title: 'start',
    })

    // One dot per day with fills; the number is how many. Green when the day bought
    // more notional than it sold, red otherwise.
    fillMarkersRef.current = days.flatMap((d, i): SeriesMarker<Time>[] => {
      if (d.fills.length === 0) return []
      const net = d.fills.reduce((a, f) => a + (f.side === 'Buy' ? f.notional : -f.notional), 0)
      return [{ time: times[i], position: 'aboveBar', shape: 'circle', color: net > 0 ? '#26a69a' : '#ef5350', text: String(d.fills.length) }]
    })

    const index = new Map(times.map((t, i) => [Number(t), i]))
    const dayAt = (time: Time | undefined) => (time == null ? undefined : index.get(Number(time)))
    chart.subscribeCrosshairMove((p) => {
      const i = dayAt(p.time)
      if (i != null) onHoverRef.current(i)
    })
    chart.subscribeClick((p) => {
      const i = dayAt(p.time)
      if (i != null) onClickRef.current(i)
    })
    chart.timeScale().fitContent()

    const ro = new ResizeObserver((entries) => {
      const w = entries[0]?.contentRect.width
      if (w) chart.applyOptions({ width: Math.floor(w) })
    })
    ro.observe(node)

    equityRef.current = equity
    cueRef.current = cue
    return () => {
      ro.disconnect()
      chart.remove()
      equityRef.current = null
      cueRef.current = null
    }
  }, [days, startingCash, benchmark])

  // Follow the cursor: band + a marker under the line. Cheap; runs on every move.
  useEffect(() => {
    const day = days[cursor]
    if (!day || !equityRef.current || !cueRef.current) return
    const t = toSecs(ms(day.ts))
    cueRef.current.setData([{ time: t, value: 1 }])
    const marker: SeriesMarker<Time> = { time: t, position: 'belowBar', shape: 'arrowUp', color: '#2962FF', text: '' }
    // setMarkers wants ascending time; the cursor marker is inserted in place.
    const all = [...fillMarkersRef.current, marker].sort((a, b) => Number(a.time) - Number(b.time))
    equityRef.current.setMarkers(all)
  }, [days, cursor])

  return (
    <div className="chart-wrap">
      <div ref={el} style={{ width: '100%' }} />
      {watermark && <div className="watermark">{watermark}</div>}
    </div>
  )
}
