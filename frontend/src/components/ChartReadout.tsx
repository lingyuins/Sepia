// The readout a dashboard chart floats beside the reading. Ported from
// Oh-My-CPA apps/web/src/shared/components/ui/tooltip.tsx (`TooltipReadout`).
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import type { ReactNode } from 'react'

export type ReadoutRow = {
  key?: string
  name?: string
  value: string
  /** The series colour; a row without one (a total) draws no mark. */
  color?: string
  share?: string
  isTotal?: boolean
}

export type ReadoutContent = { heading?: ReactNode; rows: ReadoutRow[]; notes?: ReactNode[] }

/** Turns the rows into choices: a readout pinned under a finger lets the reader pick a series. */
export type ReadoutPick = { pressedKey: string | null; onPick: (key: string) => void }

export function Readout({ heading, rows, notes, pick }: ReadoutContent & { pick?: ReadoutPick }) {
  const hasBody = rows.length > 0 || Boolean(notes?.length)
  return (
    <div className="ov-readout">
      {heading !== undefined && heading !== null && (
        <div className={`ov-readout-heading${hasBody ? ' has-body' : ''}`}>{heading}</div>
      )}
      {rows.length > 0 && (
        <div className="ov-readout-rows">
          {rows.map((row, index) => {
            const key = row.key ?? `${row.name ?? 'row'}-${index}`
            const body = (
              <>
                <span className="ov-readout-mark">{row.color && <i style={{ background: row.color }} />}</span>
                {row.name !== undefined && <span className={`ov-readout-name${row.isTotal ? ' is-total' : ''}`}>{row.name}</span>}
                <span className="ov-readout-values">
                  <span className={`ov-readout-value${row.isTotal ? ' is-total' : ''}`}>{row.value}</span>
                  {row.share !== undefined && <span className="ov-readout-share">{row.share}</span>}
                </span>
              </>
            )
            return pick ? (
              <button
                type="button"
                className="ov-readout-row is-button"
                aria-pressed={pick.pressedKey === row.key}
                onClick={() => {
                  if (row.key !== undefined) pick.onPick(row.key)
                }}
                key={key}
              >
                {body}
              </button>
            ) : (
              <div className={`ov-readout-row${row.isTotal ? ' is-total' : ''}`} key={key}>
                {body}
              </div>
            )
          })}
        </div>
      )}
      {notes && notes.length > 0 && (
        <div className="ov-readout-notes">
          {notes.map((note, index) => (
            <p key={index}>{note}</p>
          ))}
        </div>
      )}
    </div>
  )
}
