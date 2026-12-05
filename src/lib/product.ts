import { derived } from 'svelte/store';
import { language } from './i18n';

/**
 * The name the Chinese interface shows.
 *
 * A deployment that serves the knowledge base under its own domain files this
 * name with the registrar, so the page and the filing agree.
 */
export const productName = '个人Agent SAG Wiki';

/**
 * The name the other interfaces show.
 *
 * The brand carries Chinese characters, which the English interface must not
 * contain, so every other language uses this spelling.
 */
export const productNameEn = 'Personal Agent SAG Wiki';

/** The name to show for the current language. */
export const displayName = derived(language, (value) =>
  value === 'zh-CN' || value === 'zh-TW' ? productName : productNameEn,
);
