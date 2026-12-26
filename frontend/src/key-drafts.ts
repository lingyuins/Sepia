export type ProviderKeyDraftState<Check = unknown, Probe = unknown> = {
  id: number
  value: string
  configured: boolean
  models: string[] | null
  error: string | null
  check: Check | null
  probe: Probe | null
  endpointId: number
  storedId: number | null
}

export type ProviderEndpointDraftState = {
  id: number
  storedId: number | null
}

export type ProviderKeyWireDraft = {
  value: string
  models: string[] | null
  storedId: number | null
  endpointId: number
}

// Typing into a key field only changes the value: a stored key's detected
// model scope survives both editing and clearing the input back to blank.
export function updateProviderKeyValue<Check, Probe>(
  drafts: ProviderKeyDraftState<Check, Probe>[],
  id: number,
  value: string,
): ProviderKeyDraftState<Check, Probe>[] {
  return drafts.map((key) =>
    key.id === id ? { ...key, value, error: null, check: null, probe: null } : key,
  )
}

// A key can only serve the provider models its own catalog lists, so a
// limited scope starts from that intersection in provider order; models the
// upstream lists but the provider does not carry are not part of the scope.
export function detectedKeyScope(catalog: string[], detected: string[]): string[] {
  const available = new Set(detected)
  return catalog.filter((model) => available.has(model))
}

// A stored key with a non-empty value is replaced in place by its stored id
// (providerInput emits it only in key_replacements), so it must not also enter
// removed_key_ids. Blank stored keys stay untouched; dropped endpoints still
// remove their stored keys.
export function planProviderKeySave<Check, Probe, Endpoint extends ProviderEndpointDraftState>(
  keyDrafts: ProviderKeyDraftState<Check, Probe>[],
  endpointDrafts: Endpoint[],
  mode: 'single' | 'unified',
  removedKeyIds: readonly number[],
  existing: boolean,
): {
  activeDrafts: Endpoint[]
  submitKeys: ProviderKeyDraftState<Check, Probe>[]
  wireKeys: ProviderKeyWireDraft[]
  removed: number[]
} {
  const activeDrafts = mode === 'unified' ? endpointDrafts : endpointDrafts.slice(0, 1)
  const activeIds = new Set(activeDrafts.map((entry) => entry.id))
  const submitKeys = keyDrafts.filter(
    (key) => activeIds.has(key.endpointId) && (key.configured || key.value.trim() !== ''),
  )
  const removed = existing ? [...removedKeyIds] : []
  if (existing) {
    for (const key of keyDrafts) {
      if (key.storedId === null || activeIds.has(key.endpointId)) continue
      if (!removed.includes(key.storedId)) removed.push(key.storedId)
    }
  }
  const wireKeys: ProviderKeyWireDraft[] = submitKeys.map((key) => ({
    value: key.value.trim(),
    models: key.models,
    storedId: key.storedId,
    endpointId: endpointDrafts.find((entry) => entry.id === key.endpointId)?.storedId ?? -key.endpointId,
  }))
  return { activeDrafts, submitKeys, wireKeys, removed }
}
