'use strict';
// ============================================================================
// icons.js — рендер иконок инструментов с фича-флагом предпросмотра.
//
// Режимы:
//   - 'classic' (по умолчанию): один кружок из /vendor/coins/<base>.svg + буква.
//   - 'flags': двойные перекрывающиеся круглые иконки (флаги circle-flags для
//     форекса и валюты котировки, логотипы акций /icons/stocks/, SVG для
//     металлов и нефти, монеты для крипты).
//
// Переключение:
//   - URL-параметр или хэш: ?icons=flags | ?icons=classic | ?icons=default
//     (сохраняется в localStorage['terminal:icons'] для локального предпросмотра)
//   - Серверный дефолт: window.TERMINAL_CONFIG.instrumentIcons ('classic'|'flags')
// ============================================================================
(function () {
  const STORAGE_KEY = 'terminal:icons';

  const CSS = `
.coinpair { display: inline-flex; align-items: center; flex: 0 0 auto; --ic-sz: 18px; --ic-ov: -6px; --ic-ring: var(--panel, #10141d); }
.coinpair--lg { --ic-sz: 22px; --ic-ov: -7px; --ic-ring: var(--bg, #0b0e14); }
.coinpair .coinwrap { position: relative; width: var(--ic-sz); height: var(--ic-sz); flex: 0 0 var(--ic-sz); border-radius: 50%; overflow: hidden; }
.coinpair .coinwrap--quote { margin-left: var(--ic-ov); z-index: 1; box-shadow: 0 0 0 1.5px var(--ic-ring); }
.coinpair .coinbadge { position: absolute; inset: 0; display: flex; align-items: center; justify-content: center; color: #fff; font-size: 9px; font-weight: 700; line-height: 1; }
.coinpair--lg .coinbadge { font-size: 10px; }
.coinpair .coin { position: absolute; inset: 0; width: 100%; height: 100%; object-fit: cover; display: block; }
.coinpair .coin--stock { background: #fff; object-fit: contain; padding: 2px; box-sizing: border-box; }
.irow:hover .coinpair { --ic-ring: var(--panel2, #151a25); }
.irow.active .coinpair { --ic-ring: var(--panel3, #1a2130); }
`;

  if (typeof document !== 'undefined' && document.head && !document.getElementById('instrument-icons-css')) {
    const s = document.createElement('style');
    s.id = 'instrument-icons-css';
    s.textContent = CSS;
    document.head.appendChild(s);
  }

  /** @type {Record<string, string>} */
  const CURRENCY_FLAG = {
    USD: 'us', USDT: 'us', USDC: 'us',
    EUR: 'eu', GBP: 'gb', JPY: 'jp', CHF: 'ch', CAD: 'ca',
    AUD: 'au', NZD: 'nz', NOK: 'no', SEK: 'se', DKK: 'dk',
    CZK: 'cz', HUF: 'hu', PLN: 'pl', HKD: 'hk', SGD: 'sg',
    CNY: 'cn', CNH: 'cn', RUB: 'ru', TRY: 'tr', MXN: 'mx',
    ZAR: 'za', INR: 'in', BRL: 'br', KRW: 'kr',
  };

  /** @type {Record<string, { left: string, rightFlag: string, label: string, bg: string }>} */
  const COMMODITY_SPEC = {
    XAU: { left: '/icons/commodities/xau.svg', rightFlag: 'us', label: 'Au', bg: '#b8860b' },
    XAG: { left: '/icons/commodities/xag.svg', rightFlag: 'us', label: 'Ag', bg: '#7b8794' },
    USOIL: { left: '/icons/commodities/oil.svg', rightFlag: 'us', label: 'O', bg: '#222a38' },
    UKOIL: { left: '/icons/commodities/oil.svg', rightFlag: 'gb', label: 'O', bg: '#222a38' },
    URALSUSD: { left: '/icons/commodities/oil.svg', rightFlag: 'ru', label: 'O', bg: '#222a38' },
  };

  /** Редкие ETF/тикеры без PNG в локальном наборе — сразу рисуем бейдж без лишнего 404. */
  const MISSING_STOCK_LOGOS = new Set([
    'AOUT', 'AU', 'DIA', 'DPST', 'GUSH', 'LABU', 'LIT', 'NAIL', 'NUS',
    'NXTG', 'OIH', 'QCLN', 'RBRK', 'SOXL', 'RGR', 'TECL', 'TYL', 'VTV', 'VUG',
  ]);

  /** @type {Set<string>} */
  const FAILED_URLS = new Set();

  /** @param {string} s */
  function hue(s) {
    let h = 0;
    for (let i = 0; i < s.length; i += 1) h = (h * 31 + s.charCodeAt(i)) % 360;
    return h;
  }

  /** @param {string} s */
  function escAttr(s) {
    return String(s).replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  }

  /** @param {string} s */
  function safeSlug(s) {
    return String(s || '').toLowerCase().replace(/[^a-z0-9._-]/g, '');
  }

  /** @returns {'classic'|'flags'|'default'|null} */
  function readParamMode() {
    if (typeof window === 'undefined' || !window.location) return null;
    try {
      const q = new URLSearchParams(window.location.search || '');
      let v = q.get('icons');
      if (!v && window.location.hash) {
        const h = new URLSearchParams(String(window.location.hash).replace(/^#/, ''));
        v = h.get('icons');
      }
      if (v === 'flags' || v === 'classic' || v === 'default' || v === 'reset') {
        return v === 'reset' ? 'default' : v;
      }
    } catch { /* ignore */ }
    return null;
  }

  /** @param {'classic'|'flags'|'default'} next */
  function setMode(next) {
    try {
      if (next === 'default') localStorage.removeItem(STORAGE_KEY);
      else if (next === 'flags' || next === 'classic') localStorage.setItem(STORAGE_KEY, next);
    } catch { /* private mode */ }
  }

  /** @returns {'classic'|'flags'} */
  function mode() {
    const param = readParamMode();
    if (param === 'flags' || param === 'classic') {
      setMode(param);
      return param;
    }
    if (param === 'default') {
      setMode('default');
    }
    try {
      const saved = localStorage.getItem(STORAGE_KEY);
      if (saved === 'flags' || saved === 'classic') return saved;
    } catch { /* private mode */ }
    const cfg = typeof window !== 'undefined' ? window.TERMINAL_CONFIG : null;
    return cfg && cfg.instrumentIcons === 'flags' ? 'flags' : 'classic';
  }

  /** @param {string} src */
  function fail(src) {
    if (src) FAILED_URLS.add(src);
  }

  /**
   * @param {any} it
   * @param {string} base
   * @param {string} quote
   * @returns {{ mode: 'classic'|'flags', left: { src: string|null, label: string, bg: string, kind: 'coin'|'flag'|'stock'|'commodity' }, right: { src: string|null, label: string, bg: string, kind: 'flag'|'coin' } | null }}
   */
  function spec(it, base, quote) {
    const m = mode();
    const b = String(base || (it && it.symbol) || '?').toUpperCase();
    const q = String(quote || '').toUpperCase();
    const cat = it && typeof it.category === 'string' ? it.category.toLowerCase() : '';
    const defaultBg = `hsl(${hue(b)} 52% 40%)`;

    if (m !== 'flags') {
      return {
        mode: 'classic',
        left: {
          src: `/vendor/coins/${safeSlug(b)}.svg`,
          label: b[0] || '?',
          bg: defaultBg,
          kind: 'coin',
        },
        right: null,
      };
    }

    const symUp = String((it && it.symbol) || '').toUpperCase();
    const comm = COMMODITY_SPEC[b] || COMMODITY_SPEC[symUp];
    if (comm) {
      const qFlag = CURRENCY_FLAG[q] || comm.rightFlag;
      return {
        mode: 'flags',
        left: { src: comm.left, label: comm.label, bg: comm.bg, kind: 'commodity' },
        right: { src: `/vendor/flags/${qFlag}.svg`, label: q ? q[0] : '$', bg: '#2a3548', kind: 'flag' },
      };
    }

    if (cat === 'forex' || (CURRENCY_FLAG[b] && CURRENCY_FLAG[q])) {
      const lf = CURRENCY_FLAG[b];
      const rf = CURRENCY_FLAG[q];
      return {
        mode: 'flags',
        left: { src: lf ? `/vendor/flags/${lf}.svg` : null, label: b[0] || '?', bg: defaultBg, kind: 'flag' },
        right: rf ? { src: `/vendor/flags/${rf}.svg`, label: q[0] || '?', bg: `hsl(${hue(q)} 52% 40%)`, kind: 'flag' } : null,
      };
    }

    if (cat === 'stocks' || cat === 'indices') {
      const slug = safeSlug(b);
      const stockSrc = MISSING_STOCK_LOGOS.has(b) ? null : `/icons/stocks/${slug}.png`;
      const rf = CURRENCY_FLAG[q] || 'us';
      return {
        mode: 'flags',
        left: { src: stockSrc, label: b[0] || '?', bg: defaultBg, kind: 'stock' },
        right: { src: `/vendor/flags/${rf}.svg`, label: q ? q[0] : '$', bg: '#2a3548', kind: 'flag' },
      };
    }

    // Крипта и остальные пары: монета слева + флаг валюты котировки справа (USD/USDT → флаг США)
    const rf = CURRENCY_FLAG[q] || (q ? null : 'us');
    return {
      mode: 'flags',
      left: { src: `/vendor/coins/${safeSlug(b)}.svg`, label: b[0] || '?', bg: defaultBg, kind: 'coin' },
      right: rf ? { src: `/vendor/flags/${rf}.svg`, label: q ? q[0] : '$', bg: '#2a3548', kind: 'flag' } : null,
    };
  }

  /**
   * @param {{ src: string|null, label: string, bg: string, kind: string }} part
   * @param {boolean} isQuote
   */
  function circleHtml(part, isQuote) {
    const src = part.src && !FAILED_URLS.has(part.src) ? part.src : null;
    const imgCls = part.kind === 'stock' ? 'coin coin--stock' : 'coin';
    const wrapCls = isQuote ? 'coinwrap coinwrap--quote' : 'coinwrap';
    const safeSrc = src ? escAttr(src) : '';
    const img = src
      ? `<img class="${imgCls}" src="${safeSrc}" data-src="${safeSrc}" onerror="window.InstrumentIcons&&window.InstrumentIcons.fail(this.dataset.src);this.remove()" alt="">`
      : '';
    return `<span class="${wrapCls}"><span class="coinbadge" style="background:${escAttr(part.bg)}">${escAttr(part.label)}</span>${img}</span>`;
  }

  /**
   * @param {any} it
   * @param {string} base
   * @param {string} quote
   * @param {{ size?: 'sm'|'lg' }} [opts]
   * @returns {string}
   */
  function render(it, base, quote, opts) {
    const sp = spec(it, base, quote);
    if (sp.mode !== 'flags') {
      if (opts && opts.size === 'lg') {
        const s = escAttr(sp.left.src || '');
        return s ? `<img src="${s}" alt="" onerror="this.remove()">` : '';
      }
      return circleHtml(sp.left, false);
    }
    const cls = opts && opts.size === 'lg' ? 'coinpair coinpair--lg' : 'coinpair';
    return `<span class="${cls}">${circleHtml(sp.left, false)}${sp.right ? circleHtml(sp.right, true) : ''}</span>`;
  }

  window.InstrumentIcons = { mode, setMode, spec, render, fail, CURRENCY_FLAG };
})();
