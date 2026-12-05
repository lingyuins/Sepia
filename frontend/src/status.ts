import type { TranslationKey } from './i18n'

// One table for the nine request statuses the gateway stores. Every surface
// (requests table, request details, log cards, route chain) renders through
// this module, so a status the console does not know can never fall back to
// the success tone.
export type StatusTone = 'positive' | 'danger' | 'warning' | 'neutral' | 'connection'

export type StatusIcon =
  | 'success'
  | 'failed'
  | 'cancelled'
  | 'noRoute'
  | 'denied'
  | 'quota'
  | 'invalid'
  | 'pending'
  | 'routing'
  | 'unknown'

export type StatusMeta = {
  tone: StatusTone
  icon: StatusIcon
  labelKey: TranslationKey
  descriptionKey: TranslationKey
}

const STATUS_META: Record<string, StatusMeta> = {
  success: {
    tone: 'positive',
    icon: 'success',
    labelKey: 'statusSuccess',
    descriptionKey: 'statusSuccessDescription',
  },
  failed: {
    tone: 'danger',
    icon: 'failed',
    labelKey: 'statusFailed',
    descriptionKey: 'statusFailedDescription',
  },
  cancelled: {
    tone: 'neutral',
    icon: 'cancelled',
    labelKey: 'statusCancelled',
    descriptionKey: 'statusCancelledDescription',
  },
  no_route: {
    tone: 'warning',
    icon: 'noRoute',
    labelKey: 'statusNoRoute',
    descriptionKey: 'statusNoRouteDescription',
  },
  denied: {
    tone: 'danger',
    icon: 'denied',
    labelKey: 'statusDenied',
    descriptionKey: 'statusDeniedDescription',
  },
  quota_denied: {
    tone: 'warning',
    icon: 'quota',
    labelKey: 'statusQuotaDenied',
    descriptionKey: 'statusQuotaDeniedDescription',
  },
  invalid: {
    tone: 'danger',
    icon: 'invalid',
    labelKey: 'statusInvalid',
    descriptionKey: 'statusInvalidDescription',
  },
  pending: {
    tone: 'connection',
    icon: 'pending',
    labelKey: 'statusPending',
    descriptionKey: 'statusPendingDescription',
  },
  routing: {
    tone: 'connection',
    icon: 'routing',
    labelKey: 'statusRouting',
    descriptionKey: 'statusRoutingDescription',
  },
}

const UNKNOWN_STATUS: StatusMeta = {
  tone: 'neutral',
  icon: 'unknown',
  labelKey: 'statusUnknown',
  descriptionKey: 'statusUnknownDescription',
}

export const requestStatuses: string[] = Object.keys(STATUS_META)

export function isKnownStatus(status: string) {
  return Object.prototype.hasOwnProperty.call(STATUS_META, status)
}

/** The in-flight statuses render a spinning icon instead of a static one. */
export function isActiveStatus(status: string): boolean {
  return status === 'pending' || status === 'routing'
}

export function statusMeta(status: string): StatusMeta {
  return isKnownStatus(status) ? STATUS_META[status] : UNKNOWN_STATUS
}
