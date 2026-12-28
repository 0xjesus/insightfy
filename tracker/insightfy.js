/*! Insightfy tracker. MIT. No cookies, no local storage, no fingerprinting. */
(function (w, d) {
  'use strict';
  var script = d.currentScript;
  if (!script || w.insightfy) return;

  function attr(name) { return script.getAttribute('data-' + name); }
  var website = attr('website-id');
  if (!website) return;

  var host = (attr('host') || new URL(script.src, location.href).origin).replace(/\/$/, '');
  var endpoint = host + '/v1/events';
  var domains = (attr('domains') || '').split(',').map(function (s) { return s.trim(); }).filter(Boolean);
  var autocapture = attr('autocapture') !== 'false';
  var hookName = attr('before-send');
  // Counted without consent: the server gets no person id, cuts the address
  // to its network and makes the visitor a new one every day.
  var anonymous = attr('anonymous') === 'true';
  var disabled =
    (domains.length && domains.indexOf(location.hostname) < 0) ||
    w.name === 'insightfy.disabled' ||
    (attr('do-not-track') === 'true' && navigator.doNotTrack === '1');

  var FLUSH_MS = 2000, MAX_QUEUE = 40;
  var queue = [], timer = 0, person = '', visitToken = '';

  // ── is someone there ────────────────────────────────────────────────────
  // An automated browser says so in navigator.webdriver. A person moves the
  // mouse, touches, turns the wheel or types; those events are trusted only
  // when the browser itself made them, never when a script did.
  var webdriver = navigator.webdriver === true, human = false;
  var GESTURES = ['pointermove', 'pointerdown', 'touchstart', 'wheel', 'keydown'];
  function gesture(e) {
    if (!e.isTrusted || human) return;
    human = true;
    GESTURES.forEach(function (name) { w.removeEventListener(name, gesture, true); });
  }
  GESTURES.forEach(function (name) { w.addEventListener(name, gesture, { capture: true, passive: true }); });

  function currentUrl() { return location.pathname + location.search; }

  // ── sending ─────────────────────────────────────────────────────────────
  // Events wait up to two seconds and leave together: one request carries a
  // pageview and the clicks that followed it.
  function flush(leaving) {
    clearTimeout(timer);
    timer = 0;
    if (!queue.length) return;
    var body = JSON.stringify({
      website: website,
      hostname: location.hostname,
      screen: w.screen.width + 'x' + w.screen.height,
      language: navigator.language,
      id: anonymous ? '' : person,
      anonymous: anonymous || undefined,
      visit_token: visitToken,
      sent_at: Date.now(),
      g: human ? 1 : undefined,
      wd: webdriver ? 1 : undefined,
      events: queue.splice(0)
    });
    // A string body is sent as text/plain: no CORS preflight.
    if (leaving && navigator.sendBeacon && navigator.sendBeacon(endpoint, body)) return;
    // The reply carries a token that lets any server instance continue this
    // visit; it lives only in this page's memory.
    fetch(endpoint, { method: 'POST', body: body, keepalive: body.length < 60000, credentials: 'omit' })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (reply) { if (reply && reply.visit_token) visitToken = reply.visit_token; })
      .catch(function () {});
  }

  function push(event) {
    if (disabled) return;
    event.ts = Date.now();
    if (!event.url) event.url = currentUrl();
    if (hookName && typeof w[hookName] === 'function') {
      try { event = w[hookName](event.kind, event); } catch (e) { return; }
      if (!event) return;
    }
    queue.push(event);
    if (queue.length >= MAX_QUEUE) flush();
    else if (!timer) timer = setTimeout(flush, FLUSH_MS);
  }

  // ── engagement: time actually looking at the page, deepest scroll ───────
  var activeSince = 0, activeMs = 0, deepest = 0, scrollTimer = 0, pageUrl = currentUrl();

  function isActive() { return d.visibilityState === 'visible' && d.hasFocus(); }
  function resume() { if (!activeSince && isActive()) activeSince = Date.now(); }
  function pause() { if (activeSince) { activeMs += Date.now() - activeSince; activeSince = 0; } }

  // How far down the person got, in pixels. Asking the browser where the
  // page is scrolled makes it lay the page out, so it is asked at most four
  // times a second, only after a scroll, and never while the page loads.
  function onScroll() {
    if (scrollTimer) return;
    scrollTimer = setTimeout(function () {
      scrollTimer = 0;
      deepest = Math.max(deepest, (w.scrollY || 0) + w.innerHeight);
    }, 250);
  }
  function scrollPct() {
    var doc = d.documentElement;
    var height = Math.max(doc.scrollHeight, d.body ? d.body.scrollHeight : 0);
    if (!height) return 0;
    var seen = Math.max(deepest, (w.scrollY || 0) + w.innerHeight);
    return Math.min(100, Math.round(seen / height * 100));
  }

  // Sends what accumulated since the last report, so the parts add up.
  function reportEngagement() {
    pause();
    if (activeMs >= 1000) {
      push({ kind: 'engagement', url: pageUrl, active_ms: activeMs, scroll_pct: scrollPct() });
      activeMs = 0;
    }
    resume();
  }

  // ── pageviews, including single-page navigation ─────────────────────────
  var lastUrl = '';
  function pageview() {
    var url = currentUrl();
    if (url === lastUrl) return;
    var referrer = lastUrl ? location.origin + lastUrl : d.referrer;
    if (lastUrl) { reportEngagement(); deepest = 0; }
    lastUrl = pageUrl = url;
    push({ kind: 'pageview', url: url, referrer: referrer, title: d.title });
  }

  ['pushState', 'replaceState'].forEach(function (name) {
    var original = history[name];
    history[name] = function () {
      var result = original.apply(this, arguments);
      setTimeout(pageview, 0);
      return result;
    };
  });
  w.addEventListener('popstate', function () { setTimeout(pageview, 0); });

  // ── clicks: every one, described well enough to name later ──────────────
  var INTERACTIVE = 'a,button,[role="button"],input,select,textarea,label,summary,[onclick],[data-insightfy-event]';

  function selectorOf(el) {
    var parts = [];
    for (var n = el, depth = 0; n && n.nodeType === 1 && depth < 4; n = n.parentElement, depth++) {
      var part = n.tagName.toLowerCase();
      if (n.id) { parts.unshift(part + '#' + n.id); break; }
      var cls = typeof n.className === 'string' ? n.className.trim().split(/\s+/).slice(0, 2).join('.') : '';
      parts.unshift(cls ? part + '.' + cls : part);
    }
    return parts.join('>').slice(0, 300);
  }

  function textOf(el) {
    var tag = el.tagName;
    // Never read what a person typed.
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') {
      return (el.getAttribute('aria-label') || el.name || el.type || '').slice(0, 80);
    }
    return (el.getAttribute('aria-label') || el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 80);
  }

  function describe(el, e) {
    // A click made by a script (new Event('click')) has no position. The click
    // counts, without coordinates or page size, so heatmaps leave it out. NaN
    // would travel as null and the whole event would be refused.
    var at = isFinite(e.pageX) && isFinite(e.pageY);
    return {
      tag: el.tagName.toLowerCase(),
      text: textOf(el),
      selector: selectorOf(el),
      href: el.href && typeof el.href === 'string' ? el.href.slice(0, 500) : '',
      x: at ? Math.round(e.pageX) : undefined,
      y: at ? Math.round(e.pageY) : undefined,
      // The page these coordinates belong to, so a heatmap can scale them.
      w: at ? d.documentElement.scrollWidth : undefined,
      h: at ? Math.max(d.documentElement.scrollHeight, d.body ? d.body.scrollHeight : 0) : undefined
    };
  }

  function dataProps(el, prefix) {
    var props = null;
    for (var i = 0; i < el.attributes.length; i++) {
      var a = el.attributes[i];
      if (a.name.indexOf(prefix) === 0 && a.name.length > prefix.length) {
        (props = props || {})[a.name.slice(prefix.length)] = a.value;
      }
    }
    return props;
  }

  // Rage: three clicks within a second, within 30px of each other.
  var recent = [], rageUntil = 0;
  function isRage(e) {
    var now = Date.now();
    recent.push({ t: now, x: e.clientX, y: e.clientY });
    recent = recent.filter(function (c) { return now - c.t < 1000; });
    if (now < rageUntil || recent.length < 3) return false;
    var close = recent.filter(function (c) { return Math.abs(c.x - e.clientX) < 30 && Math.abs(c.y - e.clientY) < 30; });
    if (close.length < 3) return false;
    rageUntil = now + 2000;
    recent = [];
    return true;
  }

  // Dead: a click on something that looks clickable, after which the page
  // does not respond: nothing changes that was not already changing by
  // itself, nothing loads, and the page does not move.
  //
  // "By itself" matters: a page with animations changes hundreds of times a
  // second on its own. So once the person has touched the page for the
  // first time, and while they are not touching it, the tracker notes what
  // changes unprompted. Before that first touch it observes nothing: a
  // visitor who only looks costs no work. Each change counts for the element and
  // for its parent, because a carousel changes a different child every few
  // seconds and it is the container that gives the pattern away. Three
  // unprompted changes make an element, or the children of a container,
  // `noisy`. After a click, a change to anything that is not noisy counts
  // as a response, wherever it is on the page; a noisy change counts only
  // when it is next to what was clicked.
  var REGION = 'section,article,form,dialog,nav,header,footer,main,aside,[role="dialog"],[role="tabpanel"],[role="menu"]';
  var OBSERVE = { childList: true, subtree: true, attributes: true, characterData: true };
  var unprompted = w.WeakMap ? new WeakMap() : null;
  var lastInput = 0, deadLeft = 5, watching = false;

  var ambient = false;
  function touched() {
    lastInput = Date.now();
    if (!ambient) { ambient = true; watchAmbient(); }
  }
  function quiet() { return Date.now() - lastInput > 1500; }
  // <body> and <html> are everyone's ancestors: they never carry noise.
  function carrier(n) { return n && n.nodeType === 1 && n !== d.body && n !== d.documentElement; }
  function bump(n) {
    if (!carrier(n)) return;
    var seen = unprompted.get(n) || 0;
    if (seen < 3) unprompted.set(n, seen + 1);
  }
  function isNoisy(node) {
    if (!unprompted) return false;
    var el = node.nodeType === 1 ? node : node.parentNode;
    return unprompted.get(el) >= 3 || (carrier(el && el.parentNode) && unprompted.get(el.parentNode) >= 3);
  }
  function watchAmbient() {
    if (!unprompted || !w.MutationObserver) return;
    new MutationObserver(function (list) {
      // Changes soon after someone touched the page may be a response to it.
      if (!quiet() || d.visibilityState !== 'visible') return;
      for (var i = 0; i < list.length; i++) {
        var target = list[i].target;
        // Already known to be noisy, itself and through its parent: nothing to add.
        if (unprompted.get(target) >= 3 && unprompted.get(target.parentNode) >= 3) continue;
        if (target.nodeType === 1) bump(target);
        bump(target.parentNode);
      }
    }).observe(d.documentElement, OBSERVE);
  }

  function watchDead(el, info) {
    if (watching || deadLeft <= 0 || !w.MutationObserver) return;
    var tag = el.tagName;
    if (tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA' || tag === 'LABEL') return;
    if (tag === 'A' && (el.target === '_blank' || el.hasAttribute('download') || /^(mailto|tel|sms):/.test(el.getAttribute('href') || ''))) return;
    watching = true;
    var region = el.closest(REGION);
    if (!region || region === d.body) region = el.parentElement && el.parentElement !== d.body ? el.parentElement : el;
    var url = location.href, scroll = w.scrollY, alive = false;
    var resources = w.performance && performance.getEntriesByType ? performance.getEntriesByType('resource').length : 0;
    var observer = new MutationObserver(function (list) {
      for (var i = 0; i < list.length && !alive; i++) {
        var target = list[i].target;
        alive = region.contains(target) || !isNoisy(target);
      }
    });
    observer.observe(d.documentElement, OBSERVE);
    setTimeout(function () {
      observer.disconnect();
      watching = false;
      var loaded = w.performance && performance.getEntriesByType ? performance.getEntriesByType('resource').length : 0;
      if (alive || location.href !== url || Math.abs(w.scrollY - scroll) > 4 || loaded !== resources || d.visibilityState !== 'visible') return;
      deadLeft--;
      push({ kind: 'dead_click', el: info });
    }, 1000);
  }

  function onClick(e) {
    var target = e.target && e.target.nodeType === 1 ? e.target : null;
    if (!target || target.closest('[data-insightfy-ignore]')) return;
    var el = target.closest(INTERACTIVE) || target;
    var info = describe(el, e);
    if (isRage(e)) push({ kind: 'rage_click', el: info });

    var named = el.closest('[data-insightfy-event]');
    if (named) {
      push({
        kind: 'custom',
        name: named.getAttribute('data-insightfy-event'),
        props: dataProps(named, 'data-insightfy-event-'),
        el: info
      });
    }
    if (!autocapture) return;
    push({ kind: 'click', el: info });
    var clickable = el !== target || el.matches(INTERACTIVE) || getComputedStyle(el).cursor === 'pointer';
    if (clickable) watchDead(el, info);
  }

  // ── errors ──────────────────────────────────────────────────────────────
  var errorsLeft = 10, seenErrors = {};
  function reportError(name, message, stack, source) {
    message = String(message || '').slice(0, 300);
    if (errorsLeft <= 0 || seenErrors[message]) return;
    seenErrors[message] = 1;
    errorsLeft--;
    push({ kind: 'error', name: name || 'Error', props: { message: message, stack: String(stack || '').slice(0, 500), source: source || '' } });
  }

  // ── web vitals ──────────────────────────────────────────────────────────
  var vitals = {}, vitalsSent = false;
  function observe(type, handler, options) {
    try {
      var po = new PerformanceObserver(function (list) { list.getEntries().forEach(handler); });
      po.observe(Object.assign({ type: type, buffered: true }, options || {}));
    } catch (e) { /* this browser does not report this entry type */ }
  }
  if (w.PerformanceObserver) {
    observe('largest-contentful-paint', function (e) { vitals.lcp = Math.round(e.startTime); });
    observe('paint', function (e) { if (e.name === 'first-contentful-paint') vitals.fcp = Math.round(e.startTime); });
    observe('layout-shift', function (e) { if (!e.hadRecentInput) vitals.cls = Math.round(((vitals.cls || 0) + e.value) * 10000) / 10000; });
    observe('event', function (e) { if (e.interactionId && e.duration > (vitals.inp || 0)) vitals.inp = Math.round(e.duration); }, { durationThreshold: 40 });
    observe('navigation', function (e) { if (e.responseStart > 0) vitals.ttfb = Math.round(e.responseStart); });
  }
  function reportVitals() {
    if (vitalsSent || vitals.lcp === undefined) return;
    vitalsSent = true;
    var event = { kind: 'vitals', url: pageUrl };
    for (var key in vitals) event[key] = vitals[key];
    push(event);
  }

  // ── leaving ─────────────────────────────────────────────────────────────
  function leave() {
    reportEngagement();
    reportVitals();
    flush(true);
  }

  // ── public API ──────────────────────────────────────────────────────────
  var api = {
    track: function (name, props) { push({ kind: 'custom', name: String(name), props: props || null }); },
    identify: function (id, traits) {
      person = String(id || '');
      if (person && !anonymous) push({ kind: 'identify', id: person, props: traits || null });
    },
    // The person accepted (true) or withdrew (false) consent. What is queued
    // leaves under the old terms; with consent the page counts again as a
    // full visit, so its funnel starts with this page.
    consent: function (granted) {
      if (!!granted === !anonymous) return;
      flush(false);
      anonymous = !granted;
      visitToken = '';
      if (!anonymous) {
        if (person) push({ kind: 'identify', id: person, props: null });
        lastUrl = '';
        pageview();
      }
    },
    pageview: function () { lastUrl = ''; pageview(); },
    flush: function () { flush(false); },
    disable: function () { disabled = true; queue = []; },
    enable: function () { disabled = false; },
    // Whether a person has touched the page yet (the recorder waits for it).
    isHuman: function () { return human && !webdriver; }
  };
  w.insightfy = api;
  // `data-expose-as="name"` also publishes track/identify as window[name],
  // for a site whose code already calls another analytics global.
  var alias = attr('expose-as');
  if (alias && /^[A-Za-z_$][\w$]*$/.test(alias) && !w[alias]) {
    w[alias] = {
      track: function (name, data) { if (typeof name === 'string') api.track(name, data); else api.pageview(); },
      identify: function (id, data) { if (typeof id === 'string') api.identify(id, data); }
    };
  }

  d.addEventListener('click', onClick, true);
  ['pointerdown', 'keydown', 'wheel', 'touchstart'].forEach(function (name) { w.addEventListener(name, touched, { capture: true, passive: true }); });
  w.addEventListener('scroll', onScroll, { passive: true });
  w.addEventListener('focus', resume);
  w.addEventListener('blur', pause);
  d.addEventListener('visibilitychange', function () { if (d.visibilityState === 'hidden') leave(); else resume(); });
  w.addEventListener('pagehide', leave);
  w.addEventListener('error', function (e) {
    if (e.error || e.message) reportError(e.error && e.error.name, e.message, e.error && e.error.stack, e.filename ? e.filename + ':' + e.lineno : '');
  });
  w.addEventListener('unhandledrejection', function (e) {
    var r = e.reason || {};
    reportError(r.name || 'UnhandledRejection', r.message || String(r), r.stack, '');
  });

  resume();
  // As early as the document exists: a visitor who leaves before the page
  // finishes loading still counts.
  if (d.readyState === 'loading') d.addEventListener('DOMContentLoaded', pageview, { once: true });
  else pageview();
})(window, document);
