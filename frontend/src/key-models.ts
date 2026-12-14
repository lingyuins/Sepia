import type { Provider, RouteRule } from './workspace'

/// Virtual built-in model group served by the gateway (policy.rs
/// ALL_ROUTES_GROUP_ID): every enabled route slug plus its candidate models,
/// recomputed live. Never stored, edited or deleted.
export const ALL_ROUTES_GROUP_ID = -1

export function setVisibleMembers(members: string[], visible: string[], selected: boolean) {
  if (selected) return [...new Set([...members, ...visible])]
  const visibleSet = new Set(visible)
  return members.filter((member) => !visibleSet.has(member))
}

export function scopedModels(providers: Pick<Provider, 'modelsList'>[], routes: Pick<RouteRule, 'id' | 'active' | 'slug' | 'name'>[]) {
  const routeModels = routes.filter((route) => route.active).map((route) => ({ value: route.slug || String(route.id), label: route.name || route.slug || String(route.id), detail: route.slug || String(route.id), route: true }))
  const providerModels = [...new Set(providers.flatMap((provider) => provider.modelsList))].map((model) => ({ value: model, label: model, detail: '', route: false }))
  return [...routeModels, ...providerModels]
}

/// Current members of the built-in all-routes group, mirroring the backend:
/// enabled route slugs first, then their enabled candidate models, deduplicated.
export function allRouteModels(routes: Pick<RouteRule, 'id' | 'active' | 'slug' | 'candidates'>[]) {
  const members: string[] = []
  for (const route of routes) {
    if (!route.active) continue
    const slug = route.slug || String(route.id)
    if (!members.includes(slug)) members.push(slug)
    for (const candidate of route.candidates || []) {
      if (candidate.enabled && !members.includes(candidate.model)) members.push(candidate.model)
    }
  }
  return members
}
