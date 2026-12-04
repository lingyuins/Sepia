import type { RequestRecord, RouteCandidate, RouteRule } from './workspace'

export function routeDisplayCandidates(route: RouteRule): RouteCandidate[] {
  return (route.candidates || []).filter((candidate) => candidate.enabled)
}

export function latestSuccessfulRouteRequest(route: RouteRule, requests: RequestRecord[]) {
  return requests.find((request) => request.route === route.slug && request.status === 'success')
}
