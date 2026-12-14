export function enabledFirst<T>(items: readonly T[], isEnabled: (item: T) => boolean): T[] {
  return [...items].sort((left, right) => Number(isEnabled(right)) - Number(isEnabled(left)))
}
