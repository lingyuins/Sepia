import { useEffect, useState } from 'react'
import { api } from '../api'
import { useTranslation } from '../workspace'
import { DialogActions, Modal } from './UI'

type CopyResponse = { secret: string }

// Copying is the only way to read stored key material back. The TOTP code is
// verified server-side (replay-safe, rate limited) and the secret is streamed
// straight into the clipboard: it never enters React state or the DOM.
export default function KeyCopyDialog({
  open,
  keyId,
  keyName,
  onClose,
  onCopied,
}: {
  open: boolean
  keyId: number | null
  keyName: string
  onClose: () => void
  onCopied: () => void
}) {
  const t = useTranslation()
  const [code, setCode] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')

  useEffect(() => {
    if (open) {
      setCode('')
      setError('')
      setBusy(false)
    }
  }, [open])

  const close = () => {
    if (!busy) onClose()
  }

  const submit = async (event: React.FormEvent) => {
    event.preventDefault()
    if (busy || keyId === null) return
    const trimmed = code.trim()
    if (!/^\d{6}$/.test(trimmed)) {
      setError(t('totpCodeInvalid'))
      return
    }
    const clipboard = navigator.clipboard
    // Refuse before spending a one-time code when this browser cannot write
    // the clipboard at all (insecure context or unsupported browser).
    if (!clipboard || typeof clipboard.writeText !== 'function') {
      setError(t('clipboardUnavailable'))
      return
    }
    setBusy(true)
    setError('')
    let requestError: unknown = null
    const endpoint = `/api/v1/keys/${keyId}/copy`
    const body = JSON.stringify({ code: trimmed })
    try {
      if (typeof ClipboardItem === 'function' && typeof clipboard.write === 'function') {
        // Chrome and Safari check transient activation when clipboard.write()
        // is called, not when the item resolves. Handing the POST to
        // ClipboardItem as a promise keeps the write inside the submit gesture
        // while the secret is still fetched, and the plaintext resolves
        // directly into the clipboard.
        const blob = api<CopyResponse>(endpoint, { method: 'POST', body, cache: 'no-store' }).then(
          (result) => new Blob([result.secret], { type: 'text/plain' }),
          (cause) => {
            requestError = cause
            throw cause
          },
        )
        await clipboard.write([new ClipboardItem({ 'text/plain': blob })])
      } else {
        // Browsers without a promise-capable ClipboardItem fetch first and
        // write text; the plaintext stays in this local scope.
        const result = await api<CopyResponse>(endpoint, { method: 'POST', body, cache: 'no-store' }).catch((cause) => {
          requestError = cause
          throw cause
        })
        await clipboard.writeText(result.secret)
      }
      onCopied()
    } catch (cause) {
      setError(requestError ? (requestError instanceof Error ? requestError.message : String(requestError)) : t('clipboardUnavailable'))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Modal
      open={open}
      onClose={close}
      title={t('copyKeyTitle')}
      description={t('copyKeyDescription', { name: keyName })}
    >
      <form onSubmit={submit}>
        <label className="key-policy-field">
          <span>{t('totpCode')}</span>
          <input
            className="field"
            value={code}
            onChange={(event) => setCode(event.target.value.replace(/\D/g, '').slice(0, 6))}
            placeholder={t('totpCodePlaceholder')}
            inputMode="numeric"
            autoComplete="one-time-code"
            maxLength={6}
            autoFocus
          />
          <small>{t('copyKeyNote')}</small>
        </label>
        {error && <p className="key-policy-error" role="alert">{error}</p>}
        <DialogActions
          onClose={close}
          label={busy ? t('copyKeyBusy') : t('copyKeyConfirm')}
          disabled={busy}
        />
      </form>
    </Modal>
  )
}
