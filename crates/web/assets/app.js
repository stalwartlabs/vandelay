/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

(function () {
  'use strict';

  var CONFIRM = 'dialog[data-confirm]';
  var UNSHOWN = CONFIRM + ':not([open]):not([data-busy])';
  var SELECTION = 'form.selection-form';
  var SAVING = SELECTION + '.htmx-request';
  var TILE = '.table-tile';
  var ACTION = 'form[data-action]';
  var PICK = 'pick';
  var REFUSALS = TILE + ' > .notice.error, ' + TILE + ' > .notice.warn, #step-issues > .notice.error';
  var RESYNC = 'data-resync';
  var NOTES = ':scope > .notice.error, :scope > .notice.warn';
  var TEST_SUBMIT = '#test-submit';
  var PROMPT = 'section.prompt';
  var ALERTS_KEPT = 50;
  var THEME_TOGGLE = 'button.theme-toggle';
  var TOOL = 'details.tool';
  var UNLOCK_TOOL = TOOL + '.unlock';
  var PREFERS_DARK = '(prefers-color-scheme: dark)';
  var RELOAD = 'data-reload';
  var KEPT = TILE + '[id]';
  var FIELDS = 'input, textarea, select';
  var DOWNLOAD_FORM = 'form.download-form[method="post"]';
  var STEP_BODY = 'step-body';
  var ISSUES = '#step-issues > .notice.error';
  var UNLOCK = 'form[data-unlock]';
  var STEP_FIELDS = '[form="step-form"][name]';
  var STEP_ISSUES = '#step-issues';
  var STEP_NOTICES = STEP_ISSUES + ' > .notice';
  var ANSWER = 'answer';
  var STARTED = 'started';
  var ROW = '.field-row';
  var LIVE_REGION = 'live';
  var PROMPTS_REGION = 'prompts';
  var SHOWN_MS = 8000;
  var stale = new Set();
  var standing = null;
  var quiet = null;
  var opener = null;
  var held = null;
  var returning = null;
  var toggled = new Map();
  var landed = new WeakSet();
  var carried = new WeakSet();
  var deferred = null;

  function capAlerts() {
    var alerts = document.getElementById('alerts');
    if (!alerts) {
      return;
    }
    new MutationObserver(function () {
      while (alerts.childElementCount > ALERTS_KEPT) {
        (alerts.querySelector(':scope > .notice.warn') || alerts.firstElementChild).remove();
      }
    }).observe(alerts, { childList: true });
  }

  function tokenLogin() {
    var form = document.getElementById('token-login');
    var prefix = '#token=';
    if (!form || location.hash.indexOf(prefix) !== 0) {
      return;
    }
    var raw = location.hash.slice(prefix.length);
    history.replaceState(null, '', location.pathname + location.search);
    var token;
    try {
      token = decodeURIComponent(raw);
    } catch (e) {
      return;
    }
    if (!token || !form.elements.token) {
      return;
    }
    form.elements.token.value = token;
    form.submit();
  }

  function quoted(value) {
    return '"' + String(value).replace(/["\\]/g, '\\$&') + '"';
  }

  function locate(button) {
    var form = button.form;
    if (!form) {
      return null;
    }
    if (form.hasAttribute('data-action')) {
      return 'form[data-action=' + quoted(form.getAttribute('data-action')) +
        '] button[type="submit"]';
    }
    var id = form.getAttribute('id');
    if (id && button.name) {
      return '#' + CSS.escape(id) + ' button[name=' + quoted(button.name) +
        '][value=' + quoted(button.value) + ']';
    }
    return null;
  }

  function remember(event) {
    var button = event.submitter;
    if (!button || button.closest(CONFIRM)) {
      return;
    }
    opener = { element: button, selector: locate(button) };
  }

  function confirming() {
    return document.querySelector(CONFIRM) !== null;
  }

  function giveBack() {
    if (!opener || confirming()) {
      return;
    }
    var target = opener.element;
    if (!target.isConnected && opener.selector) {
      target = document.querySelector(opener.selector);
    }
    returning = opener.selector;
    opener = null;
    if (target && target.isConnected && !target.disabled) {
      target.focus();
    }
  }

  function regain() {
    var active = document.activeElement;
    if (!returning || (active && active !== document.body)) {
      return;
    }
    var target = document.querySelector(returning);
    if (target && !target.disabled) {
      target.focus();
    }
  }

  function settled() {
    returning = null;
  }

  function targeted(dialog) {
    var form = dialog.querySelector('form[hx-target]');
    return form && document.querySelector(form.getAttribute('hx-target'));
  }

  function unticks(dialog) {
    return dialog.querySelector('input[name="was"]') !== null;
  }

  function takeBack(dialog) {
    var tile = unticks(dialog) ? targeted(dialog) : null;
    if (tile) {
      revert(tile);
    }
  }

  function closed(event) {
    var dialog = event.target;
    if (!dialog.matches || !dialog.matches(CONFIRM) || dialog.hasAttribute('data-busy')) {
      return;
    }
    takeBack(dialog);
    dialog.remove();
    giveBack();
  }

  function show(root) {
    var unshown = document.querySelectorAll(UNSHOWN);
    var dialog = unshown[unshown.length - 1];
    if (!dialog || !root.contains || !root.contains(dialog)) {
      return;
    }
    Array.prototype.forEach.call(document.querySelectorAll(CONFIRM), function (other) {
      if (other !== dialog) {
        if (!other.hasAttribute('data-busy') && !unticks(dialog)) {
          takeBack(other);
        }
        other.remove();
      }
    });
    dialog.addEventListener('close', closed);
    dialog.showModal();
  }

  function owningDialog(event) {
    var elt = event.detail && event.detail.elt;
    return elt && elt.closest ? elt.closest(CONFIRM) : null;
  }

  function toggle(event) {
    var box = event.target;
    if (box.type !== 'checkbox' || !box.form || !box.form.matches(SELECTION)) {
      return;
    }
    opener = { element: box, selector: '#' + CSS.escape(box.id) };
    if (box.form.matches(SAVING)) {
      toggled.set(box.id, box.checked);
    }
  }

  function replay(tile) {
    if (!tile.matches || !tile.matches(TILE) || !tile.querySelector(SELECTION)) {
      return;
    }
    var wanted = toggled;
    toggled = new Map();
    if (tile.querySelector('.notice.error')) {
      return;
    }
    var changed = null;
    wanted.forEach(function (checked, id) {
      var box = document.getElementById(id);
      if (box && box.checked !== checked) {
        box.checked = checked;
        changed = box;
      }
    });
    if (changed) {
      changed.dispatchEvent(new Event('change', { bubbles: true }));
    }
  }

  function waiting(event) {
    var saving = document.querySelector(SAVING);
    var elt = event.detail.elt;
    if ((!saving && !held) || saving === elt) {
      return;
    }
    var tile = saving ? saving.closest(TILE) : held.tile;
    if ((tile && tile.contains(elt)) || elt.closest(ACTION) || elt.closest(CONFIRM)) {
      event.preventDefault();
    }
  }

  function edited(tile) {
    return Array.prototype.some.call(tile.querySelectorAll('input[type="search"], textarea'), function (field) {
      return field.value !== field.defaultValue;
    });
  }

  function swapping(event) {
    var tile = event.detail.target;
    if (!tile || !tile.matches || !tile.matches(TILE)) {
      return;
    }
    var from = event.detail.requestConfig.elt;
    var saving = tile.querySelector(SAVING);
    var resynced = from.hasAttribute(RESYNC);
    if ((saving && saving !== from) ||
      (held && held.tile === tile && held.from !== from) ||
      (resynced && edited(tile))) {
      event.detail.shouldSwap = false;
      if (resynced) {
        stale.add(tile.id);
      }
    } else if (resynced) {
      stale.delete(tile.id);
    }
  }

  function reload(tile) {
    var resync = document.querySelector('[' + RESYNC + '=' + quoted(tile.id) + ']');
    if (resync) {
      resync.dispatchEvent(new CustomEvent('sse:resync'));
    }
  }

  function catchUp(tile) {
    if (!tile.matches || !tile.matches(TILE) || !stale.has(tile.id) ||
      tile.querySelector(SAVING) || edited(tile)) {
      return;
    }
    stale.delete(tile.id);
    if (!carried.has(tile)) {
      carried.add(tile);
      Array.prototype.forEach.call(tile.querySelectorAll(NOTES), toAlerts);
    }
    reload(tile);
  }

  function typed(event) {
    var tile = event.target.closest && event.target.closest(TILE);
    if (tile) {
      catchUp(tile);
    }
  }

  function orphaned(event) {
    var detail = event.detail;
    var tile = detail.target;
    if (!detail.elt.hasAttribute(RESYNC) || landed.has(detail.xhr) || !tile || tile.isConnected) {
      return;
    }
    var current = document.getElementById(tile.id);
    if (current) {
      stale.add(current.id);
      catchUp(current);
    }
  }

  function landing(event) {
    if (event.detail.shouldSwap) {
      landed.add(event.detail.xhr);
    }
  }

  function toAlerts(notice) {
    var copy = document.importNode(notice, true);
    copy.removeAttribute('role');
    document.getElementById('alerts').append(copy);
  }

  function carry(answer) {
    var found = new DOMParser().parseFromString(answer, 'text/html').querySelectorAll(REFUSALS);
    Array.prototype.forEach.call(found, toAlerts);
  }

  function retake(detail) {
    var button = detail.elt.querySelector && detail.elt.querySelector(TEST_SUBMIT);
    if (!button) {
      return;
    }
    detail.xhr.addEventListener('load', function () {
      if (button.isConnected) {
        return;
      }
      var active = document.activeElement;
      var prompt = active && active.closest && active.closest(PROMPT);
      if (prompt) {
        retakeAfter(prompt);
      } else {
        retest();
      }
    });
  }

  function retest() {
    var active = document.activeElement;
    var again = document.querySelector(TEST_SUBMIT);
    if (again && (!active || active === document.body)) {
      again.focus();
    }
  }

  function retakeAfter(prompt) {
    var watcher = new MutationObserver(function () {
      if (!prompt.isConnected) {
        watcher.disconnect();
        retest();
      }
    });
    watcher.observe(prompt.parentNode || document.body, { childList: true });
  }

  function revert(tile) {
    Array.prototype.forEach.call(tile.querySelectorAll(SELECTION + ' input[type="checkbox"]'), function (box) {
      box.checked = box.defaultChecked;
    });
  }

  function unanswered(target, acted) {
    var alerts = document.getElementById('alerts');
    var note = document.createElement('p');
    note.className = 'notice error';
    note.textContent = alerts.getAttribute('data-no-answer');
    alerts.append(note);
    var id = target.getAttribute('id');
    var place = id && document.getElementById(id);
    if (!place || place.querySelector(SAVING)) {
      return;
    }
    if (place.matches(TILE)) {
      revert(place);
      reload(place);
    } else if (acted) {
      var selector = '#' + CSS.escape(id);
      htmx.ajax('GET', location.pathname + location.search, {
        target: selector,
        swap: 'outerHTML settle:0ms',
        select: selector
      }).catch(function () {});
    }
  }

  function watch(detail) {
    if (detail.requestConfig.verb !== 'post') {
      return;
    }
    var xhr = detail.xhr;
    var target = detail.target;
    var from = detail.requestConfig.elt;
    var acted = Boolean(detail.elt.closest(CONFIRM) || detail.elt.closest(ACTION));
    var failed = function () {
      release(from);
      unanswered(target, acted);
    };
    xhr.addEventListener('error', failed);
    xhr.addEventListener('timeout', failed);
    xhr.addEventListener('load', function () {
      if (!landed.has(xhr)) {
        carry(xhr.responseText);
      }
    });
  }

  function picking(event) {
    var detail = event.detail;
    if (!detail.elt.matches(SELECTION)) {
      return;
    }
    var pressed = detail.triggeringEvent && detail.triggeringEvent.submitter;
    detail.formData.delete(PICK);
    if (pressed && pressed.name === PICK) {
      detail.formData.append(PICK, pressed.value);
    }
  }

  function typedOnly(event) {
    var detail = event.detail;
    if (!detail.elt.matches || !detail.elt.matches(UNLOCK)) {
      return;
    }
    var fields = document.querySelectorAll(STEP_FIELDS);
    var typed = new Set();
    Array.prototype.forEach.call(fields, function (field) {
      if (changed(field)) {
        typed.add(field.name);
      }
    });
    Array.prototype.forEach.call(fields, function (field) {
      if (!typed.has(field.name)) {
        detail.formData.delete(field.name);
      }
    });
  }

  function posting(event) {
    watch(event.detail);
    retake(event.detail);
    if (event.detail.elt.matches && event.detail.elt.matches(SELECTION)) {
      toggled.clear();
      Array.prototype.forEach.call(document.querySelectorAll(UNSHOWN), function (unshown) {
        if (unticks(unshown)) {
          unshown.remove();
        }
      });
      if (event.detail.requestConfig.formData.has(PICK)) {
        revert(event.detail.target);
      }
    }
    var dialog = owningDialog(event);
    if (dialog) {
      dialog.setAttribute('data-busy', '');
      dialog.close();
      var tile = event.detail.target;
      if (tile.matches(TILE) && tile.querySelector(SELECTION)) {
        var from = event.detail.requestConfig.elt;
        held = { from: from, tile: tile };
        tile.inert = true;
        event.detail.xhr.addEventListener('loadend', function () {
          release(from);
        });
      }
    }
  }

  function release(from) {
    if (!held || held.from !== from) {
      return;
    }
    if (held.tile.isConnected) {
      held.tile.inert = false;
      revert(held.tile);
    }
    held = null;
  }

  function posted(event) {
    release(event.detail.requestConfig.elt);
    var dialog = owningDialog(event);
    if (dialog) {
      dialog.remove();
      giveBack();
    }
  }

  function step(event) {
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') {
      return;
    }
    var from = event.target;
    var row = from.closest && from.closest('.data-table tbody tr');
    if (!row) {
      return;
    }
    var box = from.matches('td.select input[type="checkbox"]');
    if (!box && from !== row) {
      return;
    }
    var next = event.key === 'ArrowDown' ? row.nextElementSibling : row.previousElementSibling;
    while (next) {
      var to = box ? next.querySelector('td.select input[type="checkbox"]') : next;
      if (to && (box || next.hasAttribute('tabindex'))) {
        event.preventDefault();
        if (!box) {
          row.setAttribute('tabindex', '-1');
          next.setAttribute('tabindex', '0');
        }
        to.focus();
        return;
      }
      next = event.key === 'ArrowDown' ? next.nextElementSibling : next.previousElementSibling;
    }
  }

  function changed(field) {
    if (field.closest(TILE)) {
      return false;
    }
    if (field.type === 'checkbox' || field.type === 'radio') {
      return field.checked !== field.defaultChecked;
    }
    if (field.tagName === 'SELECT') {
      return Array.prototype.some.call(field.options, function (option) {
        return option.selected !== option.defaultSelected;
      });
    }
    return field.value !== field.defaultValue;
  }

  function busy(body) {
    return confirming() || held !== null || document.querySelector(SAVING) !== null ||
      body.querySelector('.htmx-request') !== null ||
      Array.prototype.some.call(body.querySelectorAll(FIELDS), changed);
  }

  function keepTables(body, fresh) {
    Array.prototype.forEach.call(fresh.querySelectorAll(KEPT), function (tile) {
      var old = document.getElementById(tile.id);
      if (!old || !body.contains(old)) {
        return;
      }
      var resync = '[' + RESYNC + '=' + quoted(tile.id) + ']';
      var stub = fresh.querySelector(resync);
      var kept = body.querySelector(resync);
      tile.replaceWith(old);
      if (stub && kept) {
        stub.replaceWith(kept);
      }
    });
  }

  function editable(field) {
    return field.type !== 'hidden' && !field.closest(TILE);
  }

  function keepAnswers(body, fresh) {
    var issues = fresh.querySelector(STEP_ISSUES);
    if (!issues || !Array.prototype.some.call(fresh.querySelectorAll(FIELDS), editable)) {
      return;
    }
    var shown = new Set();
    Array.prototype.forEach.call(issues.children, function (notice) {
      shown.add(notice.textContent);
    });
    body.querySelectorAll(STEP_NOTICES + '.' + ANSWER + ':not(.' + STARTED + ')').forEach(function (notice) {
      if (!shown.has(notice.textContent)) {
        issues.append(notice);
      }
    });
  }

  function summaryOf(details) {
    var summary = details.querySelector(':scope > summary');
    return summary ? summary.textContent : null;
  }

  function openedIn(body) {
    var opened = [];
    Array.prototype.forEach.call(body.querySelectorAll('details[open]'), function (details) {
      if (!details.closest(TILE)) {
        opened.push(summaryOf(details));
      }
    });
    return opened;
  }

  function reopen(fresh, opened) {
    if (opened.length === 0) {
      return;
    }
    Array.prototype.forEach.call(fresh.querySelectorAll('details'), function (details) {
      if (opened.indexOf(summaryOf(details)) !== -1) {
        details.open = true;
      }
    });
  }

  function focusedIn(body) {
    var active = document.activeElement;
    if (!active || !body.contains(active) || active.closest(TILE)) {
      return null;
    }
    if (active.id) {
      return '#' + CSS.escape(active.id);
    }
    if (active.matches('a[href]')) {
      return 'a[href=' + quoted(active.getAttribute('href')) + ']';
    }
    return active.matches('button') ? locate(active) : null;
  }

  function reloading(event) {
    var detail = event.detail;
    var from = detail.requestConfig && detail.requestConfig.elt;
    if (!from || !from.hasAttribute || !from.hasAttribute(RELOAD)) {
      return;
    }
    detail.shouldSwap = false;
    var body = document.getElementById(from.getAttribute(RELOAD));
    if (!body || detail.xhr.status !== 200) {
      return;
    }
    if (busy(body)) {
      deferred = from;
      return;
    }
    deferred = null;
    var parsed = new DOMParser().parseFromString(detail.serverResponse, 'text/html');
    var found = parsed.getElementById(body.id);
    if (!found) {
      return;
    }
    var fresh = document.importNode(found, true);
    var opened = openedIn(body);
    var focused = focusedIn(body);
    keepTables(body, fresh);
    keepAnswers(body, fresh);
    body.replaceWith(fresh);
    reopen(fresh, opened);
    htmx.process(fresh);
    var target = focused && document.querySelector(focused);
    if (target && !target.disabled) {
      target.focus();
    }
  }

  function resume() {
    if (deferred === null) {
      return;
    }
    var body = deferred.isConnected && document.getElementById(deferred.getAttribute(RELOAD));
    if (!body) {
      deferred = null;
    } else if (!busy(body)) {
      var from = deferred;
      deferred = null;
      from.dispatchEvent(new CustomEvent('sse:resync'));
    }
  }

  function surfaced(elt) {
    if (elt.id !== STEP_BODY) {
      return;
    }
    var active = document.activeElement;
    var issue = elt.querySelector(ISSUES);
    if (!issue || (active && elt.contains(active) && active.matches(FIELDS))) {
      return;
    }
    var box = issue.getBoundingClientRect();
    if (box.top < 0 || box.bottom > window.innerHeight) {
      issue.scrollIntoView({ block: 'nearest' });
    }
  }

  function answering(event) {
    var detail = event.detail;
    var target = detail.target;
    if (!detail.shouldSwap || !target || target.id !== STEP_BODY || detail.requestConfig.verb !== 'post') {
      return;
    }
    standing = new Set();
    Array.prototype.forEach.call(document.querySelectorAll(STEP_NOTICES + ':not(.' + ANSWER + ')'), function (notice) {
      standing.add(notice.textContent);
    });
  }

  function answered() {
    var elt = document.getElementById(STEP_BODY);
    if (standing === null || !elt) {
      return;
    }
    Array.prototype.forEach.call(elt.querySelectorAll(STEP_NOTICES), function (notice) {
      if (!standing.has(notice.textContent)) {
        notice.classList.add(ANSWER);
      }
    });
    standing = null;
  }

  function dropAnswers() {
    document.querySelectorAll(STEP_NOTICES + '.' + ANSWER).forEach(function (notice) {
      notice.remove();
    });
  }

  function retyped(event) {
    var field = event.target;
    if (!field.matches || !field.matches(FIELDS) || field.closest(TILE) || !field.closest('#' + STEP_BODY)) {
      return;
    }
    dropAnswers();
    var row = field.closest(ROW);
    if (!row) {
      return;
    }
    row.querySelectorAll(':scope > .issue').forEach(function (issue) {
      issue.remove();
    });
    row.querySelectorAll('[aria-invalid]').forEach(function (control) {
      control.removeAttribute('aria-invalid');
    });
  }

  function toolOpened(event) {
    var tool = event.target;
    if (tool.matches && tool.matches(UNLOCK_TOOL) && tool.open) {
      dropAnswers();
    }
  }

  function hush(live) {
    if (live.textContent === '') {
      return;
    }
    clearTimeout(quiet);
    quiet = setTimeout(function () {
      live.textContent = '';
    }, SHOWN_MS);
  }

  function fade(records) {
    records.forEach(function (record) {
      record.addedNodes.forEach(function (node) {
        if (node.matches && node.matches('.notice.info')) {
          setTimeout(function () {
            node.remove();
          }, SHOWN_MS);
        }
      });
    });
  }

  function listen() {
    var live = document.getElementById(LIVE_REGION);
    if (live) {
      new MutationObserver(function () {
        hush(live);
      }).observe(live, { childList: true, characterData: true, subtree: true });
    }
    var prompts = document.getElementById(PROMPTS_REGION);
    if (prompts) {
      new MutationObserver(fade).observe(prompts, { childList: true });
    }
  }

  function asked(elt) {
    if (!elt.matches || !elt.matches(PROMPT) || !elt.closest('#prompts')) {
      return;
    }
    elt.scrollIntoView({ block: 'nearest' });
    var active = document.activeElement;
    var idle = !active || active === document.body || active.matches('button, a[href], summary');
    var field = elt.querySelector('input[type="password"]');
    if (idle && field) {
      field.focus({ preventScroll: true });
    }
  }

  function downloaded(event) {
    var form = event.target;
    if (!form.matches || !form.matches(DOWNLOAD_FORM)) {
      return;
    }
    setTimeout(function () {
      Array.prototype.forEach.call(form.querySelectorAll('input[type="password"]'), function (field) {
        field.value = '';
      });
      var ask = form.closest('details');
      if (ask) {
        ask.open = false;
      }
    }, 0);
  }

  function themeToggle(event) {
    var button = event.target.closest && event.target.closest(THEME_TOGGLE);
    if (!button) {
      return;
    }
    var shown = document.documentElement.getAttribute('data-theme') ||
      (window.matchMedia(PREFERS_DARK).matches ? 'dark' : 'light');
    button.value = shown === 'dark' ? 'light' : 'dark';
  }

  function closeTools(event) {
    var inside = event.target.closest && event.target.closest(TOOL);
    document.querySelectorAll(TOOL + '[open]').forEach(function (tool) {
      if (tool !== inside) {
        tool.open = false;
      }
    });
  }

  function escapeTool(event) {
    var from = document.activeElement;
    var tool = event.key === 'Escape' && from && from.closest && from.closest(TOOL + '[open]');
    if (!tool) {
      return;
    }
    tool.open = false;
    tool.querySelector(':scope > summary').focus();
  }

  document.addEventListener('click', themeToggle, true);
  document.addEventListener('click', closeTools);
  document.addEventListener('focusin', closeTools);
  document.addEventListener('keydown', escapeTool);
  document.addEventListener('DOMContentLoaded', tokenLogin);
  document.addEventListener('DOMContentLoaded', capAlerts);
  document.addEventListener('DOMContentLoaded', listen);
  document.addEventListener('input', retyped);
  document.addEventListener('change', retyped);
  document.addEventListener('toggle', toolOpened, true);
  document.addEventListener('submit', remember, true);
  document.addEventListener('submit', downloaded);
  document.addEventListener('keydown', step);
  document.addEventListener('htmx:load', function (event) {
    show(event.detail.elt);
    asked(event.detail.elt);
    surfaced(event.detail.elt);
    regain();
    replay(event.detail.elt);
    catchUp(event.detail.elt);
  });
  document.addEventListener('input', typed);
  document.addEventListener('input', resume);
  document.addEventListener('change', resume);
  document.addEventListener('close', resume, true);
  document.addEventListener('htmx:afterSettle', resume);
  document.addEventListener('keydown', settled, true);
  document.addEventListener('pointerdown', settled, true);
  document.addEventListener('change', toggle, true);
  document.addEventListener('htmx:confirm', waiting);
  document.addEventListener('htmx:beforeSwap', reloading);
  document.addEventListener('htmx:beforeSwap', answering);
  document.addEventListener('htmx:afterSwap', answered);
  document.addEventListener('htmx:beforeSwap', swapping);
  document.addEventListener('htmx:beforeSwap', landing);
  document.addEventListener('htmx:configRequest', picking);
  document.addEventListener('htmx:configRequest', typedOnly);
  document.addEventListener('htmx:beforeRequest', posting);
  document.addEventListener('htmx:afterRequest', posted);
  document.addEventListener('htmx:afterRequest', orphaned);
})();
