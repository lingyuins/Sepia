import type { Language, TranslationKey } from './i18n.ts'

export function localeOf(language: string) {
  return language === '简体中文' ? 'zh-CN' : language === '日本語' ? 'ja-JP' : 'en-US'
}

export function translate(
  dictionary: Record<TranslationKey, readonly string[]>,
  language: Language,
  key: TranslationKey,
  values?: Record<string, string | number>,
) {
  const languageIndex = language === '简体中文' ? 1 : language === '日本語' ? 2 : 0
  let text = dictionary[key]?.[languageIndex] || dictionary[key]?.[0] || key
  if (values) {
    text = text.replace(/\{([^{}]+), plural, one \{([^{}]*)\} other \{([^{}]*)\}\}/g, (_, name, one, other) => {
      if (!Object.prototype.hasOwnProperty.call(values, name)) return _
      return Number(values[name]) === 1 ? one : other
    })
    text = text.replace(/\{([^{}]+)\}/g, (placeholder, name) =>
      Object.prototype.hasOwnProperty.call(values, name) ? String(values[name]) : placeholder,
    )
  }
  return text
}
