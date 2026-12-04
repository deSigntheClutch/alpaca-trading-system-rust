'use client'

/**
 * Walk the run one session at a time: a range slider bound to the cursor index,
 * prev / next, and play.
 *
 * Play is a chain of 150 ms timeouts keyed on the index rather than one
 * `setInterval`: each tick reads the index it was scheduled for, so there is no
 * stale closure to work around, and reaching the last day simply stops scheduling.
 * The setState calls happen inside the timer callback, not in the effect body,
 * which is what React's set-state-in-effect rule asks for.
 */
import { useEffect, type KeyboardEvent } from 'react'

type Props = {
  index: number
  count: number
  /** Date of the cursor day, `YYYY-MM-DD`. */
  label: string
  playing: boolean
  onIndex: (i: number) => void
  onPlaying: (on: boolean) => void
}

const TICK_MS = 150

export function Scrubber({ index, count, label, playing, onIndex, onPlaying }: Props) {
  const last = Math.max(0, count - 1)

  useEffect(() => {
    if (!playing) return
    const id = setTimeout(() => {
      if (index >= last) onPlaying(false)
      else onIndex(index + 1)
    }, TICK_MS)
    return () => clearTimeout(id)
  }, [playing, index, last, onIndex, onPlaying])

  const step = (d: number) => {
    onPlaying(false)
    onIndex(Math.min(last, Math.max(0, index + d)))
  }

  // Arrow keys anywhere in the bar. The slider handles its own arrows natively,
  // so events from it are left alone to avoid stepping twice.
  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.target instanceof HTMLInputElement) return
    if (e.key === 'ArrowLeft') {
      e.preventDefault()
      step(-1)
    } else if (e.key === 'ArrowRight') {
      e.preventDefault()
      step(1)
    }
  }

  return (
    <div className="pf-scrub" onKeyDown={onKeyDown}>
      <button type="button" className="seg-btn" onClick={() => step(-1)} disabled={index <= 0} aria-label="Previous day">
        ◀
      </button>
      <button
        type="button"
        className="seg-btn pf-play"
        onClick={() => {
          if (playing) return onPlaying(false)
          if (index >= last) onIndex(0) // at the end, play restarts from the first day
          onPlaying(true)
        }}
        aria-label={playing ? 'Pause' : 'Play'}
      >
        {playing ? '❚❚ Pause' : '▶ Play'}
      </button>
      <button type="button" className="seg-btn" onClick={() => step(1)} disabled={index >= last} aria-label="Next day">
        ▶
      </button>
      <input
        className="pf-range"
        type="range"
        min={0}
        max={last}
        step={1}
        value={index}
        onChange={(e) => {
          onPlaying(false)
          onIndex(Number(e.target.value))
        }}
        aria-label="Day"
      />
      <strong className="pf-scrub-date">{label}</strong>
      <span className="dim">
        {index + 1} / {count}
      </span>
    </div>
  )
}
