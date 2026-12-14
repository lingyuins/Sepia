import { useState } from 'react'
import { Check, Layers, Pencil, Plus, Search, Trash2, X } from 'lucide-react'
import { api } from '../api'
import { ALL_ROUTES_GROUP_ID, scopedModels, setVisibleMembers } from '../key-models'
import { useTranslation, useWorkspace } from '../workspace'
import { DialogActions, Field, InfoTip, Modal } from './UI'

type EditorState = { id: number | null; name: string; description: string; members: string[] }

export default function ModelGroupsDialog({ open, onClose }: { open: boolean; onClose: () => void }) {
  const { providers, routes, modelGroups, run, notify } = useWorkspace()
  const t = useTranslation()
  const optionsByValue = new Map<string, ReturnType<typeof scopedModels>[number]>()
  for (const option of scopedModels(providers, routes)) {
    if (!optionsByValue.has(option.value)) optionsByValue.set(option.value, option)
  }
  const options = [...optionsByValue.values()]
  const [editor, setEditor] = useState<EditorState | null>(null)
  const [memberQuery, setMemberQuery] = useState('')
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)

  const normalizedMemberQuery = memberQuery.trim().toLowerCase()
  const visibleOptions = options.filter((option) => {
    return !normalizedMemberQuery || `${option.label} ${option.detail}`.toLowerCase().includes(normalizedMemberQuery)
  })
  const customGroups = modelGroups.filter((group) => group.id !== ALL_ROUTES_GROUP_ID)

  const startCreate = () => {
    setError('')
    setMemberQuery('')
    setEditor({ id: null, name: '', description: '', members: [] })
  }
  const startEdit = (group: { id: number; name: string; description: string; members: string[] }) => {
    setError('')
    setMemberQuery('')
    setEditor({ id: group.id, name: group.name, description: group.description, members: [...group.members] })
  }
  const toggleMember = (value: string) => {
    setEditor((current) => current && ({
      ...current,
      members: current.members.includes(value) ? current.members.filter((item) => item !== value) : [...current.members, value],
    }))
  }
  const selectVisible = (selected: boolean) => {
    const values = visibleOptions.map((option) => option.value)
    setEditor((current) => current && ({
      ...current,
      members: setVisibleMembers(current.members, values, selected),
    }))
  }
  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    if (!editor || busy) return
    if (!editor.name.trim()) { setError(t('modelGroupName')); return }
    setBusy(true)
    try {
      await run(() => api(editor.id === null ? '/api/v1/model-groups' : `/api/v1/model-groups/${editor.id}`, {
        method: editor.id === null ? 'POST' : 'PUT',
        body: JSON.stringify({ name: editor.name.trim(), description: editor.description.trim(), members: editor.members }),
      }), ['modelGroups'])
      notify(t('modelGroupSaved'))
      setEditor(null)
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(false)
    }
  }
  const remove = async (id: number) => {
    try {
      await run(() => api(`/api/v1/model-groups/${id}`, { method: 'DELETE' }), ['modelGroups'])
      notify(t('modelGroupDeleted'))
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    }
  }

  if (editor) {
    return (
      <Modal open={open} onClose={() => setEditor(null)} title={editor.id === null ? t('modelGroupAdd') : t('modelGroupEdit')} description={t('modelGroupEditorHint')} size="model-groups-dialog">
        <form className="model-group-editor model-group-form" onSubmit={save}>
          <div className="model-group-fields">
            <Field label={t('modelGroupName')} value={editor.name} onChange={(value) => setEditor((current) => current && ({ ...current, name: value }))} placeholder={t('modelGroupNamePlaceholder')} required />
            <Field label={t('modelGroupDescription')} value={editor.description} onChange={(value) => setEditor((current) => current && ({ ...current, description: value }))} placeholder={t('modelGroupDescriptionPlaceholder')} />
          </div>
          <fieldset className="key-policy-field model-group-members-field">
            <legend>{t('modelGroupMembers')}<InfoTip text={t('modelGroupMembersHint')} /></legend>
            <div className="model-group-search-row">
              <div className="search-field model-group-search">
                <Search size={15} aria-hidden="true" />
                <input
                  aria-label={t('modelGroupSearchMembers')}
                  placeholder={t('modelGroupSearchMembers')}
                  value={memberQuery}
                  onChange={(event) => setMemberQuery(event.target.value)}
                />
                {memberQuery && (
                  <button type="button" className="icon-button" aria-label={t('clearSearch')} onClick={() => setMemberQuery('')}>
                    <X size={14} />
                  </button>
                )}
              </div>
              <span className="model-group-selection-count">{editor.members.length} / {options.length}</span>
            </div>
            <div className="model-group-selection-actions">
              <button type="button" disabled={!visibleOptions.length} onClick={() => selectVisible(true)}>{t('selectAll')}</button>
              <button type="button" disabled={!visibleOptions.length} onClick={() => selectVisible(false)}>{t('clear')}</button>
            </div>
            {visibleOptions.length ? (
              <div className="model-group-option-list">
                {visibleOptions.map((option) => (
                  <label className={`model-group-option ${editor.members.includes(option.value) ? 'selected' : ''}`} key={option.value}>
                    <input type="checkbox" checked={editor.members.includes(option.value)} onChange={() => toggleMember(option.value)} />
                    <span>{option.label}{option.route && <small>{option.detail}</small>}</span>
                    {editor.members.includes(option.value) && <Check size={14} aria-hidden="true" />}
                  </label>
                ))}
              </div>
            ) : (
              <p className="model-group-options-empty" role="status">
                {options.length ? t('modelGroupNoMatches') : t('modelGroupNoOptions')}
              </p>
            )}
          </fieldset>
          {error && <p className="key-policy-error" role="alert">{error}</p>}
          <DialogActions onClose={() => setEditor(null)} label={t('saveChanges')} disabled={busy} />
        </form>
      </Modal>
    )
  }

  return (
    <Modal open={open} onClose={onClose} title={t('modelGroups')} description={t('modelGroupsHint')} descriptionTip size="model-groups-dialog">
      <div className="model-group-management">
        <div className="model-group-management-toolbar">
          <span className="model-group-total">{t('modelGroupCustomCount', { count: customGroups.length })}</span>
          <button type="button" className="button primary" onClick={startCreate}><Plus size={15} />{t('modelGroupAdd')}</button>
        </div>
        <div className="model-group-list">
          <div className="model-group-row model-group-row-builtin">
            <span className="model-group-icon" aria-hidden="true"><Layers size={17} /></span>
            <div className="model-group-row-content">
              <div className="model-group-row-title">
                <strong>{t('allRoutesGroupName')}</strong>
                <span className="model-group-builtin-badge">{t('modelGroupBuiltin')}</span>
                <InfoTip text={t('allRoutesGroupHint')} />
              </div>
              <p>{t('allRoutesGroupScope')}</p>
            </div>
            <span className="model-group-member-count">{t('modelsCount', { count: modelGroups.find((group) => group.id === ALL_ROUTES_GROUP_ID)?.members.length ?? 0 })}</span>
          </div>
          {customGroups.map((group) => (
            <div className="model-group-row model-group-row-custom" key={group.id}>
              <div className="model-group-row-content">
                <div className="model-group-row-title">
                  <strong>{group.name}</strong>
                  <span className="model-group-member-count">{t('modelsCount', { count: group.members.length })}</span>
                </div>
                {group.description && <p>{group.description}</p>}
                {!!group.members.length && (
                  <div className="model-chip-list model-group-member-preview">
                    {group.members.slice(0, 4).map((member) => (
                      <span className="model-chip" key={member}><code className="mono">{member}</code></span>
                    ))}
                    {group.members.length > 4 && <span className="model-group-more">+{group.members.length - 4}</span>}
                  </div>
                )}
              </div>
              <div className="model-group-row-actions">
                <button type="button" className="icon-button" onClick={() => startEdit(group)} aria-label={t('modelGroupEdit')}><Pencil size={15} /></button>
                <button type="button" className="icon-button danger-icon" onClick={() => remove(group.id)} aria-label={t('deleteNamed', { name: group.name })}><Trash2 size={15} /></button>
              </div>
            </div>
          ))}
          {!customGroups.length && (
            <div className="model-group-empty">
              <span className="model-group-icon" aria-hidden="true"><Plus size={17} /></span>
              <p>{t('modelGroupsEmptyCustom')}</p>
            </div>
          )}
        </div>
        <div className="dialog-actions model-group-dialog-actions">
          <button type="button" className="button secondary" onClick={onClose}>{t('close')}</button>
        </div>
      </div>
    </Modal>
  )
}
