// Saved bodies can be megabytes. The console only ever renders a bounded
// prefix, and a body larger than the bound is never JSON-parsed: parsing and
// stringifying it in the dialog is what made expanding the details freeze.
export const BODY_PREVIEW_CHARS = 16 * 1024

export type BodyPreview = {
  /** Text safe to render: formatted when small, clipped raw otherwise. */
  text: string
  /** True when the preview is pretty-printed JSON. */
  formatted: boolean
  /** True when the full body is longer than the rendered text. */
  truncated: boolean
  /** Full body length in UTF-16 code units (used only for disclosure). */
  total: number
}

// Never cut a surrogate pair in half: a lone high surrogate renders as a
// replacement character at the end of the preview.
function clipPreview(text: string, limit: number): string {
  if (text.length <= limit) return text
  let end = limit
  const code = text.charCodeAt(end - 1)
  if (code >= 0xd800 && code <= 0xdbff) end -= 1
  return text.slice(0, end)
}

export function bodyPreview(raw: string | null | undefined, limit = BODY_PREVIEW_CHARS): BodyPreview {
  const text = raw ?? ''
  if (!text) return { text: '', formatted: false, truncated: false, total: 0 }
  if (text.length > limit) {
    return { text: clipPreview(text, limit), formatted: false, truncated: true, total: text.length }
  }
  try {
    const pretty = JSON.stringify(JSON.parse(text), null, 2)
    return { text: clipPreview(pretty, limit), formatted: true, truncated: pretty.length > limit, total: text.length }
  } catch {
    return { text, formatted: false, truncated: false, total: text.length }
  }
}
