"use strict";

const { invoke, convertFileSrc } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
let snapshot = null;
// Which display's photo the popover shows when each has its own.
let shown = 0;
// The ID of the photo hidden since the popover opened, while Undo is offered.
let undoable = null;

function timeUntil(epochSeconds) {
  const minutes = Math.round((epochSeconds * 1000 - Date.now()) / 60000);
  if (minutes <= 1) return "soon";
  if (minutes < 60) return `in ${minutes} min`;
  const hours = Math.round(minutes / 60);
  if (hours < 36) return `in ${hours} h`;
  return `in ${Math.round(hours / 24)} days`;
}

function renderDisplays(photos) {
  const bar = $("displays");
  bar.hidden = photos.length < 2;
  bar.replaceChildren(
    ...photos.map((photo, i) => {
      const button = document.createElement("button");
      button.textContent = photo.display || `Display ${i + 1}`;
      button.title = `Show the photo on ${button.textContent}`;
      button.setAttribute("aria-pressed", String(i === shown));
      button.addEventListener("click", () => {
        shown = i;
        render(snapshot);
      });
      return button;
    }),
  );
}

// Hosted previews where the source has one; the cached copy otherwise.
function previewSrc(w) {
  if (w.preview_url) return w.preview_url;
  return w.preview_file ? convertFileSrc(w.preview_file) : "";
}

function render(s) {
  snapshot = s;
  if (shown >= s.current.length) shown = 0;
  const w = s.current[shown];
  renderDisplays(s.current);

  if (w) {
    const src = previewSrc(w);
    if ($("preview").getAttribute("src") !== src) $("preview").src = src;
    $("preview").alt = w.description || `Photo by ${w.author}`;
    $("photo").style.background = w.color || "";
    $("empty").hidden = true;
    // The location, or else the caption (Bing and Commons have no location).
    const place = w.location || w.description;
    $("location").hidden = !place;
    $("location-text").textContent = place || "";
    $("location").classList.toggle("caption", !w.location);
    $("credit").textContent = `By ${w.author}`;
    $("credit").dataset.url = w.author_url;
    $("source-link").textContent = w.source;
    $("source-link").dataset.url = w.photo_url;
    $("source-link").classList.toggle("plain", !w.photo_url);
  } else {
    $("preview").removeAttribute("src");
    $("photo").style.background = "";
    $("empty").hidden = false;
    $("empty").textContent = s.needs_setup ? "Pick a photo source in Settings" : "Fetching your first wallpaper…";
    $("location").hidden = true;
    $("credit").textContent = "";
    $("source-link").textContent = "";
  }

  const nextTitle = s.current.length > 1 && w ? `New photo for ${w.display || `display ${shown + 1}`}` : "Next wallpaper";
  $("btn-next").title = nextTitle;
  $("btn-next").setAttribute("aria-label", nextTitle);
  $("btn-next").classList.toggle("spinning", s.busy);
  $("btn-next").disabled = s.busy || s.needs_setup;
  // Until there is a photo, the empty-state text says what's happening.
  $("btn-next").hidden = !w;
  $("btn-favorite").disabled = !w;
  $("btn-hide").disabled = !w;
  // Not `disabled` while busy: that would drop the keyboard focus.
  $("btn-hide").setAttribute("aria-disabled", String(!w || s.busy));
  const file = Boolean(w && w.from_favorites);
  $("hide-hint").hidden = !file;
  if (file) $("btn-hide").setAttribute("aria-describedby", "hide-hint");
  else $("btn-hide").removeAttribute("aria-describedby");
  renderUndo(s);
  renderHidden(s.hidden_count);
  for (const id of ["btn-folder", "btn-folder-settings"]) {
    $(id).title = s.favorites_dir ? `Open ${s.favorites_dir}` : "";
  }

  const status = $("status");
  status.classList.toggle("error", Boolean(s.error));
  if (s.error) status.textContent = s.error;
  else if (s.busy) status.textContent = "Getting a new wallpaper…";
  else if (s.notice) status.textContent = s.notice;
  else if (s.settings.paused) status.textContent = "Rotation paused";
  else if (s.next_rotation_at && w) status.textContent = `Next wallpaper ${timeUntil(s.next_rotation_at)}`;
  else status.textContent = "";
}

// Offered until the popover closes or another photo is hidden, which the
// worker reports in `last_hidden`.
function renderUndo(s) {
  const button = $("btn-undo");
  const offer = undoable !== null && s.last_hidden === undoable;
  const focused = document.activeElement === button;
  button.hidden = !offer;
  if (!offer && focused) $("btn-hide").focus();
}

function renderHidden(count) {
  const photos = count === 1 ? "1 hidden photo" : `${count} hidden photos`;
  const text = count ? photos : "No hidden photos";
  // Written only when it changes, or a screen reader could repeat it.
  if ($("hidden-count").textContent !== text) $("hidden-count").textContent = text;
  $("btn-clear-hidden").hidden = count === 0;
  $("hidden-question").textContent = `Show ${photos} again?`;
  if (count === 0) askToClear(false);
}

// The confirmation replaces the button in place: a native dialog would take
// the focus, and the popover hides when it loses that.
function askToClear(asking) {
  $("hidden-photos").hidden = asking;
  $("hidden-confirm").hidden = !asking;
}

const sourceBoxes = () => [...document.querySelectorAll("input[data-source]")];
const ticked = (name) => sourceBoxes().some((b) => b.dataset.source === name && b.checked);

// Key fields and Topics only show for the sources that use them.
function syncSourceFields() {
  document.querySelector('[data-settings-panel="more"]').hidden = !ticked("unsplash");
  if (!ticked("unsplash") && !$("settings-more").hidden) showSettingsPanel("sources");
  $("unsplash-fields").hidden = !ticked("unsplash");
  $("pexels-fields").hidden = !ticked("pexels");
  $("topics-field").hidden = !ticked("unsplash");
  $("search-field").hidden = !["unsplash", "pexels", "wallhaven"].some(ticked);
}

function showSettingsPanel(name) {
  askToClear(false);
  for (const button of document.querySelectorAll("[data-settings-panel]")) {
    const active = button.dataset.settingsPanel === name;
    button.setAttribute("aria-pressed", String(active));
    $("settings-" + button.dataset.settingsPanel).hidden = !active;
  }
}

function openSettings() {
  const st = snapshot.settings;
  for (const box of sourceBoxes()) box.checked = st.sources.includes(box.dataset.source);
  $("f-key").value = "";
  $("f-key").placeholder = snapshot.has_unsplash_key ? "Leave blank to keep the current key" : "Paste your Access Key";
  $("f-pexels").value = "";
  $("f-pexels").placeholder = snapshot.has_pexels_key ? "Leave blank to keep the current key" : "Paste your API key";
  $("f-query").value = st.query;
  $("f-topics").value = st.topics;
  $("f-collections").value = st.collections || "";
  $("f-username").value = st.username || "";
  $("username-ignored").textContent = snapshot.photographer_note || "";
  showSettingsPanel("sources");
  const interval = String(st.interval_minutes);
  if (![...$("f-interval").options].some((o) => o.value === interval)) {
    $("f-interval").add(new Option(`${st.interval_minutes} minutes`, interval));
  }
  $("f-interval").value = interval;
  $("f-cap").value = st.cache_cap_mb;
  $("f-paused").checked = st.paused;
  $("f-login").checked = st.start_at_login;
  $("f-each").checked = st.per_display;
  $("settings-error").textContent = "";
  syncSourceFields();
  $("view-main").hidden = true;
  $("view-settings").hidden = false;
  $("view-settings").scrollTop = 0;
  sourceBoxes()[0].focus();
}

function closeSettings() {
  $("view-settings").hidden = true;
  $("view-main").hidden = false;
}

// The cache cap to save, or null for something that isn't a whole number.
// Blank means the default, and too small a cap is raised to the floor.
function cacheCap() {
  const field = $("f-cap");
  // A number field hides text that isn't a number: its value is then blank.
  if (field.validity.badInput) return null;
  if (field.value === "") return 200;
  const cap = Number(field.value);
  if (!Number.isSafeInteger(cap)) return null;
  // The floor is MIN_CACHE_MB in crates/core/src/config.rs (also `min` in index.html).
  // crates/core/tests/ui_contract.rs fails if the three differ (#93).
  return Math.max(20, cap);
}

async function saveSettings(event) {
  event.preventDefault();
  const settings = {
    sources: sourceBoxes().filter((b) => b.checked).map((b) => b.dataset.source),
    query: $("f-query").value,
    topics: $("f-topics").value,
    collections: $("f-collections").value,
    username: $("f-username").value,
    interval_minutes: Number($("f-interval").value),
    paused: $("f-paused").checked,
    cache_cap_mb: cacheCap(),
    start_at_login: $("f-login").checked,
    per_display: $("f-each").checked,
  };
  if (settings.sources.length === 0) {
    $("settings-error").textContent = "Tick at least one photo source.";
    return;
  }
  if (settings.cache_cap_mb === null) {
    showSettingsPanel("rotation");
    $("settings-error").textContent = "Cache cap must be a whole number of MB.";
    $("f-cap").focus();
    return;
  }
  try {
    await invoke("save_settings", {
      settings,
      accessKey: $("f-key").value || null,
      pexelsKey: $("f-pexels").value || null,
    });
    closeSettings();
  } catch (e) {
    $("settings-error").textContent = String(e);
  }
}

// The backend reads the folder from the saved config; the page only asks,
// and shows why when the folder can't be opened.
async function openFavorites(showError) {
  try {
    await invoke("open_favorites");
  } catch (e) {
    showError(String(e));
  }
}

function openLink(event) {
  event.preventDefault();
  const url = event.currentTarget.dataset.url;
  if (url) invoke("open_link", { url });
}

// With a photo per display, only the display being shown changes.
$("btn-next").addEventListener("click", () =>
  invoke("next_wallpaper", { index: snapshot && snapshot.current.length > 1 ? shown : null }),
);
$("btn-favorite").addEventListener("click", () => invoke("favorite", { index: shown }));
$("btn-hide").addEventListener("click", () => {
  const w = snapshot && snapshot.current[shown];
  if (!w || snapshot.busy) return;
  undoable = w.id;
  invoke("hide_photo", { index: shown, id: w.id });
});
$("btn-undo").addEventListener("click", () => {
  const id = undoable;
  undoable = null;
  renderUndo(snapshot);
  invoke("undo_hide", { id });
});
$("btn-clear-hidden").addEventListener("click", () => {
  askToClear(true);
  $("btn-clear-no").focus();
});
$("btn-clear-no").addEventListener("click", () => {
  askToClear(false);
  $("btn-clear-hidden").focus();
});
$("btn-clear-yes").addEventListener("click", () => {
  askToClear(false);
  $("hidden-count").focus();
  invoke("clear_hidden");
});
$("btn-folder").addEventListener("click", () =>
  openFavorites((message) => {
    $("status").classList.add("error");
    $("status").textContent = message;
  }),
);
$("btn-folder-settings").addEventListener("click", () =>
  openFavorites((message) => ($("settings-error").textContent = message)),
);
$("btn-settings").addEventListener("click", () => ($("view-settings").hidden ? openSettings() : closeSettings()));
$("btn-cancel").addEventListener("click", closeSettings);
$("btn-quit").addEventListener("click", () => invoke("quit"));
$("view-settings").addEventListener("submit", saveSettings);
for (const button of document.querySelectorAll("[data-settings-panel]")) {
  button.addEventListener("click", () => showSettingsPanel(button.dataset.settingsPanel));
}
for (const box of sourceBoxes()) box.addEventListener("change", syncSourceFields);
// The note describes the saved settings; editing them makes it stale.
for (const id of ["f-query", "f-collections", "f-username"]) {
  $(id).addEventListener("input", () => ($("username-ignored").textContent = ""));
}
$("credit").addEventListener("click", openLink);
$("source-link").addEventListener("click", openLink);
$("dev-link").dataset.url = "https://unsplash.com/developers";
$("dev-link").addEventListener("click", openLink);
$("pexels-link").dataset.url = "https://www.pexels.com/api/";
$("pexels-link").addEventListener("click", openLink);
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    if (!$("view-settings").hidden) closeSettings();
    else invoke("hide_window");
  }
});

listen("state", (e) => render(e.payload));
// Every show (tray click, the menu's Show, a second launch) starts on the
// wallpaper view, dropping unsaved Settings edits as Cancel does. Only while
// no source can supply a photo does it open on Settings, keeping any edits.
function showStartView() {
  if (!snapshot.needs_setup) closeSettings();
  else if ($("view-settings").hidden) openSettings();
}

listen("popover-shown", async () => {
  // Closing the popover ended the offer to undo.
  undoable = null;
  // Switch before the round trip, so the window doesn't show Settings first.
  if (snapshot) showStartView();
  render(await invoke("get_state"));
  showStartView();
});

invoke("get_state").then((s) => {
  render(s);
  if (s.needs_setup) openSettings();
});
