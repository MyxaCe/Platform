'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { loadWidget } = require('./helpers/load-widget');

test('по умолчанию режим classic — клиенты видят старую одиночную иконку', (t) => {
  const env = loadWidget(['icons.js']);
  t.after(() => env.cleanup());
  const I = env.window.InstrumentIcons;
  assert.equal(I.mode(), 'classic');
  const html = I.render({ symbol: 'EURUSD', category: 'forex' }, 'EUR', 'USD');
  assert.ok(!html.includes('coinpair'), 'в classic нет двойной пары');
  assert.ok(html.includes('/vendor/coins/eur.svg'));
});

test('?icons=flags включает предпросмотр и запоминает его в localStorage; ?icons=default сбрасывает', (t) => {
  const env = loadWidget(['icons.js'], { url: 'http://localhost:8888/?icons=flags' });
  t.after(() => env.cleanup());
  const I = env.window.InstrumentIcons;
  assert.equal(I.mode(), 'flags');
  assert.equal(env.window.localStorage.getItem('terminal:icons'), 'flags');

  I.setMode('classic');
  assert.equal(env.window.localStorage.getItem('terminal:icons'), 'classic');

  const envReset = loadWidget(['icons.js'], { url: 'http://localhost:8888/?icons=default' });
  t.after(() => envReset.cleanup());
  assert.equal(envReset.window.InstrumentIcons.mode(), 'classic');
  assert.equal(envReset.window.localStorage.getItem('terminal:icons'), null);
});

test('серверный TERMINAL_CONFIG.instrumentIcons=flags включает режим для всех без параметра URL', (t) => {
  const env = loadWidget(['icons.js']);
  t.after(() => env.cleanup());
  env.window.TERMINAL_CONFIG = { instrumentIcons: 'flags' };
  assert.equal(env.window.InstrumentIcons.mode(), 'flags');
});

test('форекс, крипта, металлы, нефть и акции получают правильные пары иконок в режиме flags', (t) => {
  const env = loadWidget(['icons.js'], { url: 'http://localhost:8888/?icons=flags' });
  t.after(() => env.cleanup());
  const I = env.window.InstrumentIcons;

  const fx = I.spec({ symbol: 'EURUSD', category: 'forex' }, 'EUR', 'USD');
  assert.equal(fx.left.src, '/vendor/flags/eu.svg');
  assert.equal(fx.right.src, '/vendor/flags/us.svg');

  const cr = I.spec({ symbol: 'ADA-USDT', category: 'crypto' }, 'ADA', 'USDT');
  assert.equal(cr.left.src, '/vendor/coins/ada.svg');
  assert.equal(cr.right, null, 'у крипты только иконка монеты без флага');

  const au = I.spec({ symbol: 'XAUUSD', category: 'metals' }, 'XAU', 'USD');
  assert.equal(au.left.src, '/icons/commodities/xau.svg');
  assert.equal(au.right, null, 'у металлов только своя иконка без флага');

  const oil = I.spec({ symbol: 'UKOIL', category: 'energy' }, 'UKOIL', '');
  assert.equal(oil.left.src, '/icons/commodities/oil.svg');
  assert.equal(oil.right, null, 'у сырья только своя иконка без флага');

  const aapl = I.spec({ symbol: 'AAPL', category: 'stocks' }, 'AAPL', 'USD');
  assert.equal(aapl.left.src, '/icons/stocks/aapl.png');
  assert.equal(aapl.left.kind, 'stock');
  assert.equal(aapl.right, null, 'у акций только логотип без флага');

  const etf = I.spec({ symbol: 'DIA', category: 'stocks' }, 'DIA', 'USD');
  assert.equal(etf.left.src, null, 'для ETF без PNG сразу рисуется бейдж без 404');
  assert.equal(etf.right, null);
});

test('fail() запоминает битый URL и не рендерит повторно <img> на следующем тике', (t) => {
  const env = loadWidget(['icons.js'], { url: 'http://localhost:8888/?icons=flags' });
  t.after(() => env.cleanup());
  const I = env.window.InstrumentIcons;
  const before = I.render({ symbol: 'NEWCO', category: 'stocks' }, 'NEWCO', 'USD');
  assert.ok(before.includes('/icons/stocks/newco.png'));
  I.fail('/icons/stocks/newco.png');
  const after = I.render({ symbol: 'NEWCO', category: 'stocks' }, 'NEWCO', 'USD');
  assert.ok(!after.includes('/icons/stocks/newco.png'));
  assert.ok(after.includes('coinbadge'));
});

test('Watchlist рендерит двойные иконки в режиме ?icons=flags и классические по умолчанию', async (t) => {
  const items = [{ id: 31, symbol: 'EURUSD', category: 'forex', price_decimals: 5, change: 0.2, bid: 107720, ask: 107730, high: 108000 }];

  const classicEnv = loadWidget(['market.js', 'icons.js', 'watchlist.js']);
  t.after(() => classicEnv.cleanup());
  const wl1 = classicEnv.window.Watchlist.mount(classicEnv.root, { fetch: async () => items, interval: 0 });
  await new Promise((r) => classicEnv.window.setTimeout(r, 0));
  assert.equal(classicEnv.root.querySelector('.coinpair'), null);
  wl1.destroy();

  const flagsEnv = loadWidget(['market.js', 'icons.js', 'watchlist.js'], { url: 'http://localhost:8888/?icons=flags' });
  t.after(() => flagsEnv.cleanup());
  const wl2 = flagsEnv.window.Watchlist.mount(flagsEnv.root, { fetch: async () => items, interval: 0 });
  await new Promise((r) => flagsEnv.window.setTimeout(r, 0));
  assert.ok(flagsEnv.root.querySelector('.coinpair'), 'в режиме flags в строке рендерится .coinpair');
  assert.equal(flagsEnv.root.querySelectorAll('.coinpair img').length, 2);
  wl2.destroy();
});
