import type { RequestRecord, RouteCandidate, RouteRule } from './workspace'

export function routeDisplayCandidates(route: RouteRule): RouteCandidate[] {
  return (route.candidates || []).filter((candidate) => candidate.enabled)
}

export function latestSuccessfulRouteRequest(route: RouteRule, requests: RequestRecord[]) {
  return requests.find((request) => request.route === route.slug && request.status === 'success')
}

export function selectOverviewRoute(routes: RouteRule[], requests: RequestRecord[]) {
  const enabled = routes.filter((route) => route.active)
  const latest = requests.reduce<RequestRecord | undefined>((current, request) => enabled.some((route) => route.slug === request.route) && (!current || Date.parse(request.createdAt) > Date.parse(current.createdAt)) ? request : current, undefined)
  return enabled.find((route) => route.slug === latest?.route) || enabled[0]
}
