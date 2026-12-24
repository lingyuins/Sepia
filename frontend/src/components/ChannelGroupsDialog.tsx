import { useState } from 'react'
import { Pencil, Trash2 } from 'lucide-react'
import { DialogActions, Field, Modal } from './UI'
import { api } from '../api'
import { useTranslation, useWorkspace, type ChannelGroup } from '../workspace'

// The channel-group manager: the one place custom groups are created,
// renamed and deleted. The provider editor and the Providers page filter
// both open it. Mount it only while it is open; its form state is per visit.
export function ChannelGroupsDialog({ onClose, onCreated, onDeleted }: {
  onClose: () => void
  // The editor selects a group that was just created; the page keeps its filter.
  onCreated?: (id: string) => void
  onDeleted?: (id: string) => void
}) {
  const { channelGroups, providers, notify, run, session } = useWorkspace()
  const canEdit = Boolean(session?.can_edit)
  const t = useTranslation()
  const [editingId, setEditingId] = useState<string | null>(null)
  const [name, setName] = useState('')
  const [description, setDescription] = useState('')
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const [deleteTarget, setDeleteTarget] = useState<ChannelGroup | null>(null)
  const [deleteError, setDeleteError] = useState('')
  const resetForm = () => {
    setEditingId(null)
    setName('')
    setDescription('')
    setError('')
  }
  const close = () => {
    if (busy) return
    setDeleteTarget(null)
    setDeleteError('')
    onClose()
  }
  const labelOf = (item: ChannelGroup) => {
    if (item.id === 'official') return t('officialChannels')
    if (item.id === 'free') return t('freeChannels')
    if (item.id === 'team') return t('teamChannels')
    return item.name
  }
  // How many channels still belong to the group: a group with any cannot be
  // deleted, so the count is the first thing to settle before trying.
  const detailOf = (item: ChannelGroup) => {
    const hint = item.id === 'official' ? t('officialGroupHint') : item.id === 'free' ? t('freeGroupHint') : item.id === 'team' ? t('teamGroupHint') : item.description
    const count = providers.filter((provider) => provider.group === item.id).length
    return [hint, count > 0 ? t('groupCount', { count }) : ''].filter(Boolean).join(' · ')
  }
  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    if (!canEdit || busy) return
    const trimmed = name.trim()
    if (!trimmed) { setError(t('groupNameRequired')); return }
    if (channelGroups.some((item) => item.id !== editingId && item.name.toLowerCase() === trimmed.toLowerCase())) { setError(t('groupExists')); return }
    setBusy(true)
    setError('')
    try {
      if (editingId) {
        await run(() => api(`/api/v1/groups/${encodeURIComponent(editingId)}`, {
          method: 'PUT',
          body: JSON.stringify({ name: trimmed, description: description.trim() }),
        }), ['groups'])
        notify(t('groupRenamed'))
        resetForm()
      } else {
        const id = `group-${Date.now()}`
        await run(() => api('/api/v1/groups', {
          method: 'POST',
          body: JSON.stringify({ id, name: trimmed, description: description.trim() }),
        }), ['groups'])
        notify(t('groupCreated'))
        resetForm()
        onCreated?.(id)
      }
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(false)
    }
  }
  const remove = async (event: React.FormEvent) => {
    event.preventDefault()
    if (!canEdit || !deleteTarget || busy) return
    setBusy(true)
    setDeleteError('')
    try {
      const id = deleteTarget.id
      await run(() => api(`/api/v1/groups/${encodeURIComponent(id)}`, { method: 'DELETE' }), ['groups'])
      notify(t('groupDeleted'))
      setDeleteTarget(null)
      onDeleted?.(id)
    } catch (cause) {
      setDeleteError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(false)
    }
  }
  return <>
  <Modal open={!deleteTarget} onClose={close} title={editingId ? t('renameGroup') : t('manageChannelGroups')} description={t('manageChannelGroupsHint')} size="nested-dialog channel-groups-dialog">
    <div className="channel-group-manager">
      <div className="channel-group-list">
        {channelGroups.map((item) => {
          const builtin = item.id === 'official' || item.id === 'free' || item.id === 'team'
          const detail = detailOf(item)
          return <div className={`channel-group-row ${builtin ? 'is-builtin' : ''}`} key={item.id}>
            <div className="channel-group-row-copy">
              <div className="channel-group-row-title">
                <strong>{labelOf(item)}</strong>
                {builtin && <span className="channel-group-builtin-badge">{t('modelGroupBuiltin')}</span>}
              </div>
              {detail && <small>{detail}</small>}
            </div>
            {!builtin && canEdit && (
              <div className="channel-group-row-actions">
                <button type="button" className="icon-button" disabled={busy} aria-label={t('editNamed', { name: item.name })} title={t('editNamed', { name: item.name })} onClick={() => { setEditingId(item.id); setName(item.name); setDescription(item.description); setError('') }}>
                  <Pencil size={15} />
                </button>
                <button type="button" className="icon-button danger-icon" disabled={busy} aria-label={t('deleteNamed', { name: item.name })} title={t('deleteNamed', { name: item.name })} onClick={() => { setDeleteError(''); setDeleteTarget(item) }}>
                  <Trash2 size={15} />
                </button>
              </div>
            )}
          </div>
        })}
        {!channelGroups.length && <p className="channel-group-empty">{t('keyNoGroups')}</p>}
      </div>
      {canEdit ? (
        <form className="channel-group-form" onSubmit={save}>
          <div className="channel-group-form-head">
            <strong>{editingId ? t('renameGroup') : t('createGroup')}</strong>
            {editingId && <button type="button" className="button text-button" disabled={busy} onClick={resetForm}>{t('cancel')}</button>}
          </div>
          <Field label={t('groupName')} value={name} onChange={setName} required placeholder={t('groupNamePlaceholder')} />
          <Field label={t('groupDescription')} value={description} onChange={setDescription} placeholder={t('groupDescriptionPlaceholder')} />
          {error && <p className="key-policy-error" role="alert">{error}</p>}
          <DialogActions onClose={close} label={editingId ? t('saveChanges') : t('createGroup')} disabled={busy} />
        </form>
      ) : (
        <div className="dialog-actions">
          <button type="button" className="button secondary" onClick={close}>{t('close')}</button>
        </div>
      )}
    </div>
  </Modal>
  <Modal open={!!deleteTarget} onClose={() => { if (!busy) { setDeleteTarget(null); setDeleteError('') } }} title={t('deleteGroupTitle')} description={t('deleteGroupWarning', { name: deleteTarget?.name || '' })} size="nested-dialog">
    <div className="delete-warning">
      <Trash2 size={17} />
      <span>{t('deleteGroupReferences')}</span>
    </div>
    <form onSubmit={remove}>
      {deleteError && <p className="key-policy-error" role="alert">{deleteError}</p>}
      <DialogActions onClose={() => { if (!busy) { setDeleteTarget(null); setDeleteError('') } }} label={busy ? t('loading') : t('deleteGroupConfirm')} disabled={busy} danger />
    </form>
  </Modal>
  </>
}
