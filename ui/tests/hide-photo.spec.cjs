// Issue #105: "Never show this again" in the popover, its Undo, and the
// hidden list in Settings. The worker is faked: each command answers with the
// snapshot the real one would publish.
const { test: base, expect } = require('@playwright/test');
const { pathToFileURL } = require('node:url');
const path = require('node:path');
// Its keys must match Snapshot in crates/core/src/service/view.rs (#93).
const fixture = require('./fixtures/state.json');

const test = base.extend({
  page: async ({ page }, use) => {
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    page.on('console', message => { if (message.type() === 'error') errors.push(message.text()); });
    await page.route(/^https?:/, route => route.abort());
    await page.addInitScript(({ snapshot, preview }) => {
      window.recordedCalls = [];
      const listeners = {};
      let hidden = 0;
      window.publish = change => {
        snapshot = { ...snapshot, ...change };
        listeners.state?.({ payload: structuredClone(snapshot) });
      };
      window.showAgain = () => listeners['popover-shown']?.({ payload: null });
      const worker = {
        hide_photo: ({ index, id }) => {
          hidden += 1;
          window.publish({ busy: true, hidden_count: hidden, last_hidden: id });
          const current = snapshot.current.map((photo, i) =>
            (i === index ? { ...photo, id: id + '-next' } : photo));
          window.finishRotation = () =>
            window.publish({ busy: false, current, notice: "Hidden. It won't be shown again." });
        },
        undo_hide: () => window.publish({ hidden_count: --hidden, last_hidden: null }),
        clear_hidden: () => window.publish({ hidden_count: hidden = 0, last_hidden: null }),
      };
      window.__TAURI__ = {
        core: {
          convertFileSrc: () => preview,
          invoke: async (command, args) => {
            window.recordedCalls.push({ command, args });
            if (command === 'get_state') return structuredClone(snapshot);
            worker[command]?.(args);
          },
        },
        event: { listen: async (name, callback) => { listeners[name] = callback; return () => {}; } },
      };
    }, {
      snapshot: fixture,
      preview: pathToFileURL(path.resolve('app/tests/e2e/fixtures/blue.png')).href,
    });
    await page.goto(pathToFileURL(path.resolve('ui/index.html')).href);
    await expect(page.locator('#credit')).toHaveText('By Fixture artist');
    await use(page);
    expect(errors, 'browser console and uncaught errors').toEqual([]);
  },
});

const calls = (page, command) =>
  page.evaluate(command => window.recordedCalls.filter(c => c.command === command).map(c => c.args), command);
const publish = (page, change) => page.evaluate(change => window.publish(change), change);
const finishRotation = page => page.evaluate(() => window.finishRotation());
const button = (page, name) => page.getByRole('button', { name, exact: true });
const hideButton = page => button(page, 'Never show this again');
const undoButton = page => button(page, 'Undo');

// Tabs through the page until `target` has the focus.
async function tabTo(page, target) {
  // WebKit's Tab can skip buttons, as Safari's does by default; Alt+Tab doesn't.
  const key = page.context().browser().browserType().name() === 'webkit' ? 'Alt+Tab' : 'Tab';
  for (let i = 0; i < 30; i++) {
    if (await target.evaluate(el => el === document.activeElement)) return;
    await page.keyboard.press(key);
  }
  throw new Error('Tab never reached the button');
}

test('hides the photo being viewed, and only that one', async ({ page }) => {
  await button(page, 'External').click();
  await hideButton(page).click();
  // Until the next photo is up, a second click can't hide it too.
  await expect(hideButton(page)).toHaveAttribute('aria-disabled', 'true');
  await hideButton(page).click({ force: true });
  expect(await calls(page, 'hide_photo')).toEqual([{ index: 1, id: 'synthetic-1' }]);
  await finishRotation(page);
  await expect(page.locator('#status')).toHaveText("Hidden. It won't be shown again.");
  await hideButton(page).click();
  expect((await calls(page, 'hide_photo'))[1]).toEqual({ index: 1, id: 'synthetic-1-next' });
});

test('Undo is offered until it is used, another photo is hidden or the popover closes', async ({ page }) => {
  await expect(undoButton(page)).toBeHidden();
  await hideButton(page).click();
  await finishRotation(page);
  // It outlasts the notice and later snapshots.
  await publish(page, { notice: null });
  await expect(undoButton(page)).toBeVisible();
  await undoButton(page).click();
  expect(await calls(page, 'undo_hide')).toEqual([{ id: 'synthetic-0' }]);
  await expect(undoButton(page)).toBeHidden();

  // Another photo hidden: Undo is about that one.
  await hideButton(page).click();
  await finishRotation(page);
  await hideButton(page).click();
  await finishRotation(page);
  await undoButton(page).click();
  expect((await calls(page, 'undo_hide'))[1]).toEqual({ id: 'synthetic-0-next-next' });

  // Closed and reopened: the worker could still undo, but the offer is over.
  await hideButton(page).click();
  await finishRotation(page);
  await expect(undoButton(page)).toBeVisible();
  await page.evaluate(() => window.showAgain());
  await expect(undoButton(page)).toBeHidden();
  await publish(page, {});
  await expect(undoButton(page)).toBeHidden();
});

test('for a favorite it says that the file stays and rotation skips it', async ({ page }) => {
  const says = 'Its file stays; rotation will skip it.';
  await expect(page.locator('#hide-hint')).toBeVisible();
  await expect(page.locator('#hide-hint')).toHaveText(says);
  await expect(hideButton(page)).toHaveAccessibleDescription(says);
  await publish(page, { current: [{ ...fixture.current[0], source: 'Pexels', from_favorites: false }] });
  await expect(page.locator('#hide-hint')).toBeHidden();
  await expect(hideButton(page)).toHaveAccessibleDescription('');
});

test('without a wallpaper there is nothing to hide', async ({ page }) => {
  await publish(page, { current: [] });
  await expect(hideButton(page)).toBeDisabled();
});

test('hide and Undo work from the keyboard without losing the focus', async ({ page }) => {
  await tabTo(page, hideButton(page));
  await page.keyboard.press('Enter');
  expect(await calls(page, 'hide_photo')).toHaveLength(1);
  await expect(hideButton(page)).toBeFocused();
  await finishRotation(page);
  await expect(hideButton(page)).toBeFocused();
  await tabTo(page, undoButton(page));
  await page.keyboard.press('Space');
  expect(await calls(page, 'undo_hide')).toHaveLength(1);
  await expect(hideButton(page)).toBeFocused();
});

test('Settings counts the hidden photos and clears them after a confirmation', async ({ page }) => {
  await button(page, 'Settings').click();
  await button(page, 'Rotation').click();
  const count = page.locator('#hidden-count');
  const clear = button(page, 'Clear hidden photos');
  const confirm = button(page, 'Clear list');
  const keep = button(page, 'Keep hidden');
  await expect(count).toHaveText('No hidden photos');
  await expect(clear).toBeHidden();
  await publish(page, { hidden_count: 1 });
  await expect(count).toHaveText('1 hidden photo');
  await publish(page, { hidden_count: 12 });
  await expect(count).toHaveText('12 hidden photos');

  // By keyboard: the safe answer has the focus, and backing out keeps the list.
  await tabTo(page, clear);
  await page.keyboard.press('Enter');
  await expect(page.getByRole('group', { name: 'Show 12 hidden photos again?' })).toBeVisible();
  await expect(keep).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(clear).toBeFocused();
  expect(await calls(page, 'clear_hidden')).toHaveLength(0);

  // A question left open is not still there on the next visit.
  await clear.click();
  await button(page, 'Sources').click();
  await button(page, 'Rotation').click();
  await expect(confirm).toBeHidden();

  await clear.click();
  await confirm.click();
  expect(await calls(page, 'clear_hidden')).toHaveLength(1);
  await expect(count).toHaveText('No hidden photos');
  await expect(count).toBeFocused();
  expect(await calls(page, 'save_settings'), 'it is not part of Save').toHaveLength(0);
});

// Everything visible is inside the window and on top.
async function expectFits(page) {
  const problems = await page.evaluate(() => {
    const issues = [];
    const visible = el => el.getClientRects().length > 0;
    for (const el of document.querySelectorAll('html, body, form, form section')) {
      if (visible(el) && (el.scrollHeight > el.clientHeight + 1 || el.scrollWidth > el.clientWidth + 1)) {
        issues.push('overflow: ' + (el.id || el.tagName));
      }
    }
    for (const el of [...document.querySelectorAll('button, input, select, footer a')].filter(visible)) {
      const r = el.getBoundingClientRect();
      if (r.left < 0 || r.top < 0 || r.right > 340 || r.bottom > 452) issues.push('outside: ' + el.outerHTML);
      const hit = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
      const plain = el.classList.contains('plain'); // no link, so no pointer events
      if (!plain && hit !== el && !el.contains(hit)) issues.push('covered: ' + el.outerHTML);
    }
    const hint = document.querySelector('#hide-hint');
    if (visible(hint) && hint.scrollWidth > hint.clientWidth) issues.push('the hint is cut off');
    return issues;
  });
  expect(problems).toEqual([]);
}

test('the wallpaper view and the confirmation fit 340 by 452', async ({ page }, info) => {
  const shot = name => page.screenshot({ path: info.outputPath(name + '.png') });
  await expectFits(page);
  await hideButton(page).click();
  await finishRotation(page);
  await expect(undoButton(page)).toBeVisible();
  await expectFits(page);
  await shot('undo');
  // An error wraps to a second line; what it pushes down stays on screen.
  await publish(page, { error: "Photo of the day offered only photos you've hidden. ".repeat(3) });
  await expectFits(page);
  await shot('error');
  await publish(page, { hidden_count: 2000 });
  await button(page, 'Settings').click();
  await button(page, 'Rotation').click();
  await expectFits(page);
  await shot('count');
  await button(page, 'Clear hidden photos').click();
  await expectFits(page);
  await shot('confirm');
});
