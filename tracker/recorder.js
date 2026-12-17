/*! Insightfy session recorder. MIT. Uses rrweb's record build (MIT), bundled above. */
(function (w, d) {
  'use strict';
  var script = d.currentScript;
  if (!script || w.insightfyRecorder || !w.rrwebRecord) return;

  function attr(name) { return script.getAttribute('data-' + name); }
  var website = attr('website-id');
  if (!website) return;

  var host = (attr('host') || new URL(script.src, location.href).origin).replace(/\/$/, '');
  var endpoint = host + '/v1/replay';
  var domains = (attr('domains') || '').split(',').map(function (s) { return s.trim(); }).filter(Boolean);
  var sample = attr('sample') === null ? 100 : Number(attr('sample'));
  var maxMinutes = Number(attr('max-minutes')) || 30;

  if ((domains.length && domains.indexOf(location.hostname) < 0) || w.name === 'insightfy.disabled') return;
  // An automated browser is never recorded.
  if (navigator.webdriver === true) return;
  if (attr('do-not-track') === 'true' && navigator.doNotTrack === '1') return;
  // Record this page load, or not, once: `data-sample="20"` records one in five.
  if (!(Math.random() * 100 < sample)) return;

  var FLUSH_MS = 5000, MAX_EVENTS = 200;
  var events = [], visitToken = '', stop = null;

  function flush(leaving) {
    if (!events.length) return;
    var body = JSON.stringify({
      website: website,
      hostname: location.hostname,
      url: location.pathname + location.search,
      visit_token: visitToken,
      events: events.splice(0)
    });
    // While leaving there is no time to compress: a small tail goes as a beacon.
    if (leaving && body.length < 60000 && navigator.sendBeacon && navigator.sendBeacon(endpoint, body)) return;
    // Recordings are repetitive text: gzip makes them several times smaller.
    var ready = w.CompressionStream && !leaving
      ? new Response(new Blob([body]).stream().pipeThrough(new CompressionStream('gzip'))).arrayBuffer()
      : Promise.resolve(body);
    ready
      .then(function (payload) {
        var size = payload.byteLength === undefined ? payload.length : payload.byteLength;
        return fetch(endpoint, { method: 'POST', body: payload, keepalive: size < 60000, credentials: 'omit' });
      })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (reply) { if (reply && reply.visit_token) visitToken = reply.visit_token; })
      .catch(function () {});
  }

  // Nothing is recorded until a person is there: the first trusted mouse
  // move, touch, wheel or key. A bot that only loads the page leaves no
  // recording, and a person's recording starts with what they saw then.
  var timer = 0, started = false;
  var GESTURES = ['pointermove', 'pointerdown', 'touchstart', 'wheel', 'keydown'];

  function start() {
    if (started) return;
    started = true;
    GESTURES.forEach(function (name) { w.removeEventListener(name, onGesture, true); });
    stop = w.rrwebRecord.record({
      emit: function (event) {
        events.push(event);
        if (events.length >= MAX_EVENTS) flush(false);
      },
      // What a person types never leaves the page. Text is kept unless
      // `data-mask-text="true"`; `data-block` hides whole elements.
      maskAllInputs: true,
      maskTextSelector: attr('mask-text') === 'true' ? '*' : null,
      blockSelector: attr('block') || '[data-insightfy-block]',
      sampling: { mousemove: 50, scroll: 150, media: 800, input: 'last' },
      recordCanvas: false,
      collectFonts: false
    });

    // The snapshot of the page is the heavy part: send it right away, so a
    // short visit is not lost with it.
    setTimeout(function () { flush(false); }, 1000);
    timer = setInterval(function () { flush(false); }, FLUSH_MS);
    setTimeout(function () {
      if (stop) stop();
      clearInterval(timer);
      flush(false);
    }, maxMinutes * 60000);
  }

  function onGesture(e) { if (e.isTrusted) start(); }

  d.addEventListener('visibilitychange', function () { if (d.visibilityState === 'hidden') flush(true); });
  w.addEventListener('pagehide', function () { flush(true); });
  // The tracker may have seen the person already (the click that accepted
  // the cookie notice loaded this script).
  if (w.insightfy && typeof w.insightfy.isHuman === 'function' && w.insightfy.isHuman()) start();
  else GESTURES.forEach(function (name) { w.addEventListener(name, onGesture, { capture: true, passive: true }); });

  w.insightfyRecorder = {
    stop: function () {
      GESTURES.forEach(function (name) { w.removeEventListener(name, onGesture, true); });
      started = true;
      if (stop) stop();
      clearInterval(timer);
      flush(false);
    }
  };
})(window, document);
