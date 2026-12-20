import { useEffect, useState } from 'react'
import { api } from '../api'
import { useWorkspace, useTranslation } from '../workspace'
import { DialogActions, Modal } from './UI'

type CopyResponse = { secret: string }

// The TOTP code is verified server-side (replay-safe, rate limited). The
// revealed secret stays only in this dialog so a user can copy it manually
// when the browser cannot write to the clipboard, and is cleared on close.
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
  const { settings } = useWorkspace()
  const requiresTotp = settings.requireTotpForKeyCopy
  const [code, setCode] = useState('')
  const [secret, setSecret] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')

  useEffect(() => {
    if (open) {
      setCode('')
      setSecret('')
      setError('')
      setBusy(false)
    }
  }, [open])

  const close = () => {
    if (!busy) {
      setCode('')
      setSecret('')
      setError('')
      onClose()
    }
  }

  const writeToClipboard = async (value: string) => {
    const clipboard = navigator.clipboard
    try {
      if (typeof ClipboardItem === 'function' && typeof clipboard?.write === 'function') {
        await clipboard.write([
          new ClipboardItem({ 'text/plain': new Blob([value], { type: 'text/plain' }) }),
        ])
        return true
      }
      if (typeof clipboard?.writeText === 'function') {
        await clipboard.writeText(value)
        return true
      }
    } catch {
      return false
    }
    return false
  }

  const submit = async (event: React.FormEvent) => {
    event.preventDefault()
    if (busy || keyId === null) return
    if (secret) {
      setBusy(true)
      setError('')
      try {
        if (await writeToClipboard(secret)) onCopied()
        else setError(t('copyKeyClipboardUnavailable'))
      } finally {
        setBusy(false)
      }
      return
    }
    const trimmed = code.trim()
    if (requiresTotp && !/^\d{6}$/.test(trimmed)) {
      setError(t('totpCodeInvalid'))
      return
    }
    const clipboard = navigator.clipboard
    setBusy(true)
    setError('')
    let requestError: unknown = null
    const endpoint = `/api/v1/keys/${keyId}/copy`
    const body = JSON.stringify(requiresTotp ? { code: trimmed } : {})
    const requestSecret = () => api<CopyResponse>(endpoint, { method: 'POST', body, cache: 'no-store' })
    try {
      if (typeof ClipboardItem === 'function' && typeof clipboard?.write === 'function') {
        // Chrome and Safari check transient activation when clipboard.write()
        // is called, not when the item resolves. Handing the POST to
        // ClipboardItem as a promise keeps the write inside the submit gesture
        // while the secret is still fetched, and the plaintext resolves
        // directly into the clipboard. Keep a copy in the dialog as a manual
        // fallback when the browser rejects the clipboard write.
        const resultPromise = requestSecret().then(
          (result) => {
            setSecret(result.secret)
            return result
          },
          (cause) => {
            requestError = cause
            throw cause
          },
        )
        const blob = resultPromise.then((result) => new Blob([result.secret], { type: 'text/plain' }))
        try {
          await clipboard.write([new ClipboardItem({ 'text/plain': blob })])
          onCopied()
        } catch (cause) {
          // A browser may reject the write before resolving the item promise.
          // Wait for the response so the verified secret is still displayed.
          await resultPromise.catch(() => undefined)
          if (requestError) throw requestError
          throw cause
        }
      } else {
        // Browsers without a promise-capable ClipboardItem fetch first, reveal
        // the secret in the dialog, and then try the regular clipboard API.
        const result = await requestSecret().catch((cause) => {
          requestError = cause
          throw cause
        })
        setSecret(result.secret)
        if (!(await writeToClipboard(result.secret))) throw new Error('clipboard unavailable')
        onCopied()
      }
    } catch (cause) {
      setError(requestError ? (requestError instanceof Error ? requestError.message : String(requestError)) : t('copyKeyClipboardUnavailable'))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Modal
      open={open}
      onClose={close}
      title={t('copyKeyTitle')}
      description={t(requiresTotp ? 'copyKeyDescription' : 'copyKeyNoTotpDescription', { name: keyName })}
    >
      <form onSubmit={submit}>
        {secret ? (
          <label className="key-policy-field">
            <span>{t('copyKeySecretLabel')}</span>
            <input
              className="field key-copy-secret"
              value={secret}
              readOnly
              autoFocus
              onFocus={(event) => event.currentTarget.select()}
              onClick={(event) => event.currentTarget.select()}
              aria-label={t('copyKeySecretLabel')}
            />
            <small>{t('copyKeyManualHint')}</small>
          </label>
        ) : requiresTotp ? (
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
        ) : (
          <p className="setting-note">{t('copyKeyNoTotpNote')}</p>
        )}
        {error && <p className="key-policy-error" role="alert">{error}</p>}
        <DialogActions
          onClose={close}
          label={busy ? t('copyKeyBusy') : secret ? t('copyKeyRetry') : t('copyKeyConfirm')}
          disabled={busy}
        />
      </form>
    </Modal>
  )
}
