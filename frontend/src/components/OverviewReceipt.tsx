// Ported from Oh-My-CPA apps/web/src/features/dashboard/components/receipt:
// ReceiptShowcase.tsx (stage, printer, release, actions, modal behaviour),
// ReceiptPaper.tsx (the paper's DOM) and receiptImage.ts (the exported picture).
// The itemisation is two folded lists (keys, then models) because Sepia has no
// key x model cube.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.

import { Fragment, useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { Copy, Download, LoaderCircle, X } from 'lucide-react'
import { getModelBrand } from '../model-brand'
import { buildReceiptSheet, RECEIPT_CSS, type ReceiptInput, type ReceiptItem, type ReceiptRow } from '../overview-receipt'
import { useTranslation, useWorkspace } from '../workspace'
import './overview-receipt.css'

export type { ReceiptInput, ReceiptItem }

const EXIT_MS = 120
const FOCUSABLE = 'button:not([disabled]), a[href], input:not([disabled]), [tabindex]:not([tabindex="-1"])'
const EXPORT_MARGIN = 40
const EXPORT_SCALE = 2

function pad(value: number): string {
  return String(value).padStart(2, '0')
}

function loadImage(url: string): Promise<HTMLImageElement> {
  return new Promise((resolve, reject) => {
    const image = new Image()
    image.onload = () => resolve(image)
    image.onerror = () => reject(new Error('the receipt could not be drawn'))
    image.src = url
  })
}

function downloadBlob(blob: Blob, name: string) {
  const url = URL.createObjectURL(blob)
  const anchor = document.createElement('a')
  anchor.href = url
  anchor.download = name
  document.body.appendChild(anchor)
  anchor.click()
  anchor.remove()
  window.setTimeout(() => URL.revokeObjectURL(url), 1000)
}

/**
 * Draws the receipt element into a PNG.
 *
 * The element is cloned into a standalone SVG document with the receipt's own stylesheet, then
 * drawn onto a canvas at twice its size. The page's stylesheet does not reach that document, so
 * the paper's monospace face is written into RECEIPT_CSS by value - the faces it names are the
 * device's own, which an SVG image may draw. Its marks are data URIs, so the document reaches
 * nothing outside itself.
 */
async function drawReceipt(paper: HTMLElement): Promise<Blob> {
  const width = Math.ceil(paper.offsetWidth) + EXPORT_MARGIN * 2
  // The torn foot hangs below the element's box.
  const height = Math.ceil(paper.offsetHeight) + EXPORT_MARGIN * 2 + 8

  const clone = paper.cloneNode(true) as HTMLElement
  clone.style.width = `${paper.offsetWidth}px`
  const wrapper = document.createElement('div')
  wrapper.setAttribute('xmlns', 'http://www.w3.org/1999/xhtml')
  wrapper.style.cssText = `width:${width}px;height:${height}px;padding:${EXPORT_MARGIN}px;box-sizing:border-box;background:linear-gradient(160deg, #e9e6df, #d9d5cc)`
  const style = document.createElement('style')
  style.textContent = `${RECEIPT_CSS}.ov-receipt-paper{filter:drop-shadow(0 14px 28px rgba(40,32,20,.18)) drop-shadow(0 1px 2px rgba(40,32,20,.08))}`
  wrapper.append(style, clone)

  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}"><foreignObject width="100%" height="100%">${new XMLSerializer().serializeToString(wrapper)}</foreignObject></svg>`
  const image = await loadImage(`data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`)
  const canvas = document.createElement('canvas')
  canvas.width = width * EXPORT_SCALE
  canvas.height = height * EXPORT_SCALE
  const context = canvas.getContext('2d')
  if (!context) throw new Error('the receipt could not be drawn')
  context.scale(EXPORT_SCALE, EXPORT_SCALE)
  context.drawImage(image, 0, 0)
  const blob = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, 'image/png'))
  canvas.width = canvas.height = 0
  if (!blob) throw new Error('the receipt could not be encoded')
  return blob
}

function Rows({ rows }: { rows: readonly ReceiptRow[] }) {
  return (
    <dl className="ov-receipt-rows">
      {rows.map((row) => (
        <div key={row.label} className={`ov-receipt-row${row.tone ? ` is-${row.tone}` : ''}`}>
          <dt>{row.label}</dt>
          <dd>{row.value}</dd>
        </div>
      ))}
    </dl>
  )
}

/** A model's mark as the paper draws it: a mono data URI silhouette, so an exported picture carries it too. */
function ModelMark({ model }: { model?: string }) {
  const paths = model ? getModelBrand(model).glyph.paths : []
  if (paths.length === 0) return <span className="ov-receipt-mark is-blank" aria-hidden="true" />
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="#4b4b50">${paths.map((d) => `<path d="${d}"/>`).join('')}</svg>`
  return <img className="ov-receipt-mark" src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`} alt="" aria-hidden="true" />
}

export function OverviewReceipt({
  input,
  onClose,
  onNotify,
}: {
  input: ReceiptInput
  onClose: () => void
  onNotify: (message: string) => void
}): JSX.Element {
  const t = useTranslation()
  const { settings } = useWorkspace()
  const [isLeaving, setIsLeaving] = useState(false)
  const [pending, setPending] = useState<'copy' | 'download' | null>(null)
  const [isSettled, setIsSettled] = useState(settings.reducedMotion)
  const [isPrinterAway, setIsPrinterAway] = useState(settings.reducedMotion)
  const [issuedAt] = useState(() => Date.now())
  const paperRef = useRef<HTMLElement>(null)
  const rootRef = useRef<HTMLDivElement>(null)

  const sheet = buildReceiptSheet(input, t, issuedAt)

  const exitTimer = useRef<number | undefined>(undefined)
  const close = useCallback(() => {
    if (isLeaving) return
    setIsLeaving(true)
    exitTimer.current = window.setTimeout(onClose, settings.reducedMotion ? 0 : EXIT_MS)
  }, [isLeaving, onClose, settings.reducedMotion])
  // A receipt unmounted while it is still leaving (the page navigated away) must not close anything later.
  useEffect(() => () => window.clearTimeout(exitTimer.current), [])
  const closeRef = useRef(close)
  useLayoutEffect(() => {
    closeRef.current = close
  }, [close])

  // Modal for as long as it is open: focus moves in, Tab cycles within, and the control that opened
  // it takes focus back once it has gone.
  useEffect(() => {
    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null
    const root = rootRef.current
    root?.focus()
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        closeRef.current()
        return
      }
      if (event.key !== 'Tab' || !root) return
      const stops = [...root.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((element) => element.getClientRects().length > 0)
      if (stops.length === 0) {
        event.preventDefault()
        return
      }
      const first = stops[0]
      const last = stops[stops.length - 1]
      const active = document.activeElement
      if (event.shiftKey ? active === first || active === root || !root.contains(active) : active === last || !root.contains(active)) {
        event.preventDefault()
        ;(event.shiftKey ? last : first).focus()
      }
    }
    document.addEventListener('keydown', onKeyDown)
    return () => {
      document.removeEventListener('keydown', onKeyDown)
      opener?.focus()
    }
  }, [])

  // The clipboard takes images only on a secure page; elsewhere the action stays in view, disabled.
  const canCopy = typeof window !== 'undefined'
    && window.isSecureContext
    && typeof navigator.clipboard?.write === 'function'
    && typeof ClipboardItem !== 'undefined'

  const produce = async (action: 'copy' | 'download') => {
    const paper = paperRef.current
    if (!paper || pending) return
    setPending(action)
    try {
      const image = await drawReceipt(paper)
      if (action === 'copy') {
        await navigator.clipboard.write([new ClipboardItem({ 'image/png': image })])
        onNotify(t('dashReceiptCopied'))
      } else {
        const day = new Date(issuedAt)
        downloadBlob(image, `sepia-receipt-${day.getFullYear()}${pad(day.getMonth() + 1)}${pad(day.getDate())}.png`)
      }
    } catch {
      onNotify(t('dashReceiptExportFailed'))
    } finally {
      setPending(null)
    }
  }

  return createPortal(
    <div
      ref={rootRef}
      className={`ov-receipt-stage${isLeaving ? ' is-leaving' : ''}${settings.reducedMotion ? ' is-reduced' : ''}`}
      role="dialog"
      aria-modal="true"
      aria-label={t('dashReceiptDialogTitle')}
      tabIndex={-1}
    >
      <style>{RECEIPT_CSS}</style>
      <div className="ov-receipt-stage-backdrop" onClick={close} />
      {/* Close belongs to the stage, not the paper, so the paper's two actions stay centred under it. */}
      <button type="button" className="icon-button ov-receipt-stage-close" onClick={close} aria-label={t('close')} title={t('close')}>
        <X size={16} aria-hidden="true" />
      </button>
      <div
        className={`ov-receipt-stage-scroll${isSettled ? '' : ' is-printing'}`}
        onClick={(event) => { if (event.target === event.currentTarget) close() }}
      >
        <div className="ov-receipt-stage-inner">
          <div
            className={`ov-receipt-stage-printer${isPrinterAway ? ' is-printing' : ''}`}
            aria-hidden="true"
            onAnimationEnd={(event) => { if (event.animationName === 'ov-receipt-printer-in') setIsPrinterAway(true) }}
          >
            <span className="ov-receipt-stage-printer-mouth" />
            <span className="ov-receipt-stage-printer-led" />
          </div>
          <div className="ov-receipt-stage-feed">
            <div
              className="ov-receipt-stage-paper"
              onAnimationEnd={(event) => { if (event.animationName === 'ov-receipt-release') setIsSettled(true) }}
            >
              <div className="ov-receipt-stage-slip">
                <article ref={paperRef} className="ov-receipt-paper">
                  <header className="ov-receipt-head">
                    <svg className="ov-receipt-logo" viewBox="0 0 78 18" height={17} role="img" aria-label="Sepia">
                      <g transform="skewY(-12)" fill="#1c1c1e">
                        <rect x="0" y="0" width="18" height="4" rx="2.5" />
                        <rect x="7" y="7" width="13" height="4" rx="2.5" />
                        <rect x="0" y="14" width="9" height="4" rx="2.5" />
                      </g>
                      <text
                        x="26"
                        y="14.5"
                        fill="#1c1c1e"
                        fontSize="15"
                        fontWeight="700"
                        fontFamily="ui-monospace, 'SF Mono', Menlo, Consolas, 'Liberation Mono', monospace"
                      >
                        Sepia
                      </text>
                    </svg>
                    <h2 className="ov-receipt-title">{sheet.title}</h2>
                    <p className="ov-receipt-tagline">{sheet.tagline}</p>
                  </header>
                  <hr className="ov-receipt-rule" />
                  <Rows rows={sheet.meta} />
                  <hr className="ov-receipt-rule" />
                  <section className="ov-receipt-total">
                    <span className="ov-receipt-total-label">{sheet.totalLabel}</span>
                    <span className="ov-receipt-total-value">{sheet.total}</span>
                    <span className="ov-receipt-total-note">{sheet.totalNote}</span>
                  </section>
                  <hr className="ov-receipt-rule" />
                  <Rows rows={sheet.summary} />
                  <hr className="ov-receipt-rule" />
                  <div className="ov-receipt-items">
                    <div className="ov-receipt-line ov-receipt-items-head">
                      {sheet.itemsHeader.map((cell, index) => <span key={index}>{cell}</span>)}
                    </div>
                    {sheet.placeholder && <p className="ov-receipt-placeholder">{sheet.placeholder}</p>}
                    {sheet.keys.map((line, index) => (
                      <Fragment key={`key-${line.label}-${index}`}>
                        <div className={`ov-receipt-line ov-receipt-key${line.isMuted ? ' is-muted' : ''}`}>
                          <span className="ov-receipt-line-name"><span>{line.label}</span></span>
                          <span>{line.requests}</span>
                          <span>{line.amount}</span>
                        </div>
                        {line.detail && <p className="ov-receipt-key-detail">{line.detail}</p>}
                      </Fragment>
                    ))}
                    {sheet.keys.length > 0 && sheet.models.length > 0 && <div className="ov-receipt-items-break" aria-hidden="true" />}
                    {sheet.models.map((line, index) => (
                      <div key={`model-${line.label}-${index}`} className={`ov-receipt-line ov-receipt-model${line.isMuted ? ' is-muted' : ''}`}>
                        <span className="ov-receipt-line-name">
                          <ModelMark model={line.model} />
                          <span>{line.label}</span>
                        </span>
                        <span>{line.requests}</span>
                        <span>{line.amount}</span>
                      </div>
                    ))}
                  </div>
                  <hr className="ov-receipt-rule" />
                  <Rows rows={sheet.tokens} />
                  <hr className="ov-receipt-rule" />
                  <footer className="ov-receipt-foot">
                    <span>{sheet.footer}</span>
                  </footer>
                </article>
              </div>
            </div>
          </div>
          <div className="ov-receipt-stage-actions" role="toolbar" aria-label={t('dashReceiptDialogTitle')}>
            <button
              type="button"
              className="button secondary"
              title={canCopy ? undefined : t('dashReceiptCopyUnavailable')}
              disabled={!canCopy || pending !== null}
              aria-busy={pending === 'copy'}
              onClick={() => void produce('copy')}
            >
              {pending === 'copy'
                ? <LoaderCircle className="ov-receipt-spin" size={15} aria-hidden="true" />
                : <Copy size={15} aria-hidden="true" />}
              {t('dashReceiptCopy')}
            </button>
            <button
              type="button"
              className="button primary"
              disabled={pending !== null}
              aria-busy={pending === 'download'}
              onClick={() => void produce('download')}
            >
              {pending === 'download'
                ? <LoaderCircle className="ov-receipt-spin" size={15} aria-hidden="true" />
                : <Download size={15} aria-hidden="true" />}
              {t('dashReceiptDownload')}
            </button>
          </div>
        </div>
      </div>
    </div>,
    document.body,
  )
}
