const { test: base, expect } = require('@playwright/test');
const { pathToFileURL } = require('node:url');
const path = require('node:path');
// This fixture's keys must match Snapshot, Settings and WallpaperView in
// crates/core/src/service/view.rs. crates/core/tests/ui_contract.rs checks them (#93).
const snapshot = require('./fixtures/state.json');

// Install before app.js executes. Every IPC call is recorded, including reads.
const test = base.extend({
  // The backend's snapshot when the popover first loads.
  initialState: [snapshot, { option: true }],
  page: async ({ page, initialState }, use) => {
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    page.on('console', message => { if (message.type() === 'error') errors.push(message.text()); });
    await page.route(/^https?:/, route => route.abort());
    await page.addInitScript(({ snapshot, preview }) => {
      window.recordedCalls = [];
      const listeners = {};
      window.emitState = state => listeners.state?.({ payload: state });
      // The Rust side emits popover-shown each time the tray icon, the menu's
      // Show or a second launch shows the popover (show_popover in main.rs).
      window.emitPopoverShown = () => listeners['popover-shown']?.({ payload: null });
      // Like the worker's notify hook: get_state returns it and a state event carries it.
      window.publishState = state => { snapshot = state; listeners.state?.({ payload: state }); };
      window.__TAURI__ = {
        core: {
          convertFileSrc: () => preview,
          invoke: async (command, args) => {
            window.recordedCalls.push({ command, args });
            if (command === 'get_state') return structuredClone(snapshot);
            if (command === 'save_settings') snapshot.settings = args.settings;
          },
        },
        event: { listen: async (name, callback) => { listeners[name] = callback; return () => {}; } },
      };
    }, {
      snapshot: initialState,
      preview: pathToFileURL(path.resolve('app/tests/e2e/fixtures/blue.png')).href,
    });
    await page.goto(pathToFileURL(path.resolve('ui/index.html')).href);
    await expect(page.locator('#credit')).toHaveText('By Fixture artist');
    await use(page);
    expect(errors, 'browser console and uncaught errors').toEqual([]);
  },
});

async function calls(page, command) {
  return page.evaluate(command => window.recordedCalls.filter(call => call.command === command), command);
}

async function expectFits(page) {
  const problems = await page.evaluate(() => {
    const issues = [];
    const visible = el => el.getClientRects().length > 0;
    for (const el of document.querySelectorAll('html, body, form, form section')) {
      if (visible(el) && (el.scrollHeight > el.clientHeight + 1 || el.scrollWidth > el.clientWidth + 1)) {
        issues.push('overflow: ' + (el.id || el.tagName));
      }
    }
    const controls = [...document.querySelectorAll('button, input, select')].filter(visible);
    for (const el of controls) {
      const r = el.getBoundingClientRect();
      if (r.left < 0 || r.top < 0 || r.right > 340 || r.bottom > 452) issues.push('outside viewport: ' + el.outerHTML);
      const hit = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
      if (hit !== el && !el.contains(hit)) issues.push('covered control: ' + el.outerHTML);
    }
    const section = [...document.querySelectorAll('form section')].find(visible);
    const blocks = [document.querySelector('.settings-tabs'), ...section.children,
      document.querySelector('.actions'), document.querySelector('#btn-quit')].filter(visible);
    for (let i = 0; i < blocks.length; i++) {
      const a = blocks[i].getBoundingClientRect();
      for (const el of blocks.slice(i + 1)) {
        const b = el.getBoundingClientRect();
        if (Math.min(a.right, b.right) - Math.max(a.left, b.left) > 1 &&
            Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top) > 1) {
          issues.push('overlap: ' + blocks[i].outerHTML + ' / ' + el.outerHTML);
        }
      }
    }
    return issues;
  });
  expect(problems).toEqual([]);
}

test('every settings view fits 340 by 452 without clipping, overlap or scrolling', async ({ page }) => {
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  for (const name of ['Sources', 'More sources', 'API keys', 'Rotation']) {
    await page.getByRole('button', { name, exact: true }).click();
    await expectFits(page);
  }
});

test('Refresh sends the shown display index, including after a state event', async ({ page }) => {
  await page.getByRole('button', { name: 'New photo for Built-in', exact: true }).click();
  await page.getByRole('button', { name: 'External', exact: true }).click();
  await page.evaluate(state => window.emitState(state), snapshot);
  await page.getByRole('button', { name: 'New photo for External', exact: true }).click();
  expect(await calls(page, 'next_wallpaper')).toEqual([
    { command: 'next_wallpaper', args: { index: 0 } },
    { command: 'next_wallpaper', args: { index: 1 } },
  ]);
});

test('Refresh requests all displays when one photo covers them', async ({ page }) => {
  await page.evaluate(state => window.emitState({ ...state, current: [state.current[0]] }), snapshot);
  await expect(page.locator('#displays')).toBeHidden();
  await page.getByRole('button', { name: 'Next wallpaper', exact: true }).click();
  expect(await calls(page, 'next_wallpaper')).toEqual([{ command: 'next_wallpaper', args: { index: null } }]);
});

test('saving settings sends the complete edited payload and keys', async ({ page }) => {
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.locator('[data-source="daily"]').uncheck();
  await page.locator('[data-source="wallhaven"]').uncheck();
  await page.locator('#f-query').fill('ocean');
  await page.locator('#f-topics').fill('nature');
  await page.getByRole('button', { name: 'More sources', exact: true }).click();
  await page.locator('#f-collections').fill('67890');
  await page.locator('#f-username').fill('test-artist');
  await page.getByRole('button', { name: 'API keys', exact: true }).click();
  await page.locator('#f-key').fill('synthetic-unsplash-key');
  await page.locator('#f-pexels').fill('synthetic-pexels-key');
  await page.getByRole('button', { name: 'Rotation', exact: true }).click();
  await page.locator('#f-interval').selectOption('360');
  await page.locator('#f-cap').fill('80');
  await page.locator('#f-each').uncheck();
  await page.locator('#f-paused').check();
  await page.locator('#f-login').check();
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  expect(await calls(page, 'save_settings')).toEqual([{
    command: 'save_settings',
    args: {
      settings: { sources: ['unsplash', 'pexels', 'favorites'], query: 'ocean', topics: 'nature',
        collections: '67890', username: 'test-artist', interval_minutes: 360, paused: true,
        cache_cap_mb: 80, start_at_login: true, per_display: false },
      accessKey: 'synthetic-unsplash-key', pexelsKey: 'synthetic-pexels-key',
    },
  }]);
  await expect(page.locator('#view-settings')).toBeHidden();
});

test('blank keys preserve saved credentials and no source prevents saving', async ({ page }) => {
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  expect((await calls(page, 'save_settings'))[0].args).toEqual({
    settings: snapshot.settings, accessKey: null, pexelsKey: null,
  });
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  for (const source of snapshot.settings.sources) await page.locator('[data-source="' + source + '"]').uncheck();
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(page.getByRole('alert')).toHaveText('Tick at least one photo source.');
  expect(await calls(page, 'save_settings')).toHaveLength(1);
});

// Issue #112: the browser dropped Save without a word when a field on a hidden
// tab didn't pass its own checks.
test('a cache cap that is not a multiple of 10 can be saved from any tab', async ({ page }) => {
  await page.locator('#btn-settings').click();
  await page.locator('[data-settings-panel="rotation"]').click();
  await page.locator('#f-cap').fill('125');
  await page.locator('[data-settings-panel="sources"]').click();
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  const saved = await calls(page, 'save_settings');
  expect(saved).toHaveLength(1);
  expect(saved[0].args.settings.cache_cap_mb).toBe(125);
});

test.describe('with a saved cache cap of 25', () => {
  test.use({ initialState: { ...snapshot, settings: { ...snapshot.settings, cache_cap_mb: 25 } } });

  test('changing only the search saves once and keeps the cap', async ({ page }) => {
    await page.locator('#btn-settings').click();
    await page.locator('#f-query').fill('ocean');
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    const saved = await calls(page, 'save_settings');
    expect(saved).toHaveLength(1);
    expect(saved[0].args.settings).toEqual({ ...snapshot.settings, query: 'ocean', cache_cap_mb: 25 });
  });
});

test('a cache cap that cannot be saved opens Rotation and says so', async ({ page }) => {
  await page.locator('#btn-settings').click();
  await page.locator('[data-settings-panel="rotation"]').click();
  await page.locator('#f-cap').fill('20.5');
  await page.locator('[data-settings-panel="sources"]').click();
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(page.locator('#settings-error')).toHaveText('Cache cap must be a whole number of MB.');
  await expect(page.locator('#f-cap')).toBeVisible();
  await expect(page.locator('#f-cap')).toBeFocused();
  await expectFits(page);
  expect(await calls(page, 'save_settings')).toEqual([]);
  // Once it is fixed, Save works.
  await page.locator('#f-cap').fill('21');
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  expect((await calls(page, 'save_settings'))[0].args.settings.cache_cap_mb).toBe(21);
  await expect(page.locator('#view-settings')).toBeHidden();
});

// The class of bug behind #112: whatever is in the form and whichever tab is
// open, Save either saves or shows a message.
test('Save never does nothing, whatever the cache cap and the open tab', async ({ page }) => {
  // What is typed, and what is saved; null means a message instead.
  const caps = [['20', 20], ['21', 21], ['256', 256], ['1e2', 100], ['', 200], ['5', 20], ['0', 20], ['-30', 20],
    ['20.5', null], ['1e', null], ['99999999999999999999', null]];
  for (const [typed, expected] of caps) {
    for (const tab of ['sources', 'more', 'keys', 'rotation']) {
      const what = `"${typed}" from ${tab}`;
      await page.evaluate(() => { window.recordedCalls = []; });
      await page.locator('#btn-settings').click();
      await page.locator('[data-settings-panel="rotation"]').click();
      await page.locator('#f-cap').fill('');
      await page.locator('#f-cap').pressSequentially(typed);
      await page.locator(`[data-settings-panel="${tab}"]`).click();
      await page.getByRole('button', { name: 'Save', exact: true }).click();
      const saved = (await calls(page, 'save_settings')).map(call => call.args.settings.cache_cap_mb);
      expect(saved, what).toEqual(expected === null ? [] : [expected]);
      if (expected === null) {
        await expect(page.locator('#settings-error'), what).not.toBeEmpty();
        await page.locator('#btn-cancel').click();
      }
      await expect(page.locator('#view-settings'), what).toBeHidden();
    }
  }
});

async function expectMainView(page) {
  await expect(page.locator('#view-main')).toBeVisible();
  await expect(page.locator('#view-settings')).toBeHidden();
}

async function expectSettingsView(page) {
  await expect(page.locator('#view-settings')).toBeVisible();
  await expect(page.locator('#view-main')).toBeHidden();
}

// Issue #82: closed while Settings was open, the popover reopened on Settings.
test('reopening the popover from the tray shows the wallpaper view, not Settings', async ({ page }) => {
  await expectMainView(page);
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await expectSettingsView(page);
  await page.locator('#f-query').fill('unsaved edit');
  // The popover hides on blur with Settings open; the tray icon shows it again.
  await page.evaluate(() => window.emitPopoverShown());
  await expectMainView(page);
  await expect(page.locator('#credit')).toHaveText('By Fixture artist');
  // Unsaved edits are dropped, as Cancel and Escape drop them.
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await expect(page.locator('#f-query')).toHaveValue(snapshot.settings.query);
  expect(await calls(page, 'save_settings')).toEqual([]);
});

// Issue #42: a popover left hidden for the grace period is destroyed, and the
// next show builds a new webview that loads the page from scratch.
test('a popover re-created after hiding loads the current state on the wallpaper view', async ({ page }) => {
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await page.locator('#f-query').fill('unsaved edit');
  await page.keyboard.press('Escape');
  await expectMainView(page);
  await page.keyboard.press('Escape');
  expect(await calls(page, 'hide_window'), 'Escape hides the popover').toHaveLength(1);

  // The worker moved on while the popover was gone; the backend has the news.
  const later = structuredClone(snapshot);
  later.current[0].author = 'Later artist';
  await page.addInitScript(state => {
    const { invoke } = window.__TAURI__.core;
    window.__TAURI__.core.invoke = async (command, args) => {
      if (command !== 'get_state') return invoke(command, args);
      window.recordedCalls.push({ command, args });
      return structuredClone(state);
    };
  }, later);
  await page.reload();

  await expect(page.locator('#credit')).toHaveText('By Later artist');
  await expectMainView(page);
  expect(await calls(page, 'get_state'), 'the new page asks the backend').toHaveLength(1);
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  await expect(page.locator('#f-query')).toHaveValue(snapshot.settings.query);
  await page.getByRole('button', { name: 'Cancel', exact: true }).click();
  // The rebuilt popover still drives the worker.
  await page.getByRole('button', { name: 'New photo for Built-in', exact: true }).click();
  expect(await calls(page, 'next_wallpaper')).toEqual([{ command: 'next_wallpaper', args: { index: 0 } }]);
  expect(await calls(page, 'save_settings')).toEqual([]);
});

test.describe('first run with no usable photo source', () => {
  // Unsplash alone, with no key: no source can supply a photo.
  const setup = { ...snapshot, needs_setup: true, has_unsplash_key: false, has_pexels_key: false,
    settings: { ...snapshot.settings, sources: ['unsplash'] } };
  test.use({ initialState: setup });

  test('Settings opens on its own until a source can supply a photo', async ({ page }) => {
    await expectSettingsView(page);
    await page.locator('[data-source="wallhaven"]').check();
    // Reopening during setup keeps Settings and the edit in progress.
    await page.evaluate(() => window.emitPopoverShown());
    await expectSettingsView(page);
    await expect(page.locator('[data-source="wallhaven"]')).toBeChecked();
    await page.getByRole('button', { name: 'Cancel', exact: true }).click();
    await expectMainView(page);
    await page.evaluate(() => window.emitPopoverShown());
    await expectSettingsView(page);

    await page.locator('[data-source="favorites"]').check();
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    await expectMainView(page);
    expect((await calls(page, 'save_settings'))[0].args.settings.sources).toEqual(['unsplash', 'favorites']);
    // The worker reloads the saved config: Favorites needs no key.
    await page.evaluate(state => window.publishState(state),
      { ...setup, needs_setup: false, settings: { ...setup.settings, sources: ['unsplash', 'favorites'] } });
    await page.evaluate(() => window.emitPopoverShown());
    await expectMainView(page);
  });
});
