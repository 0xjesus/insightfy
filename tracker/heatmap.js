/*! Insightfy heatmap drawing helper. MIT.
 *
 * insightfyHeatmap.draw(canvas, points, options)
 *
 * `points` is what POST /v1/reports/heatmap returns: [{x, y, n}] with x and y
 * as fractions (0 to 1) of the page or screen. Size the canvas like the
 * picture it sits on (a screenshot, an iframe) and call draw.
 * Options: radius (pixels, default 6% of the width), opacity (0 to 1, default 0.75).
 */
(function (w) {
  'use strict';

  // Cold to hot: blue, cyan, green, yellow, red.
  var RAMP = [[0, 0, 255], [0, 255, 255], [0, 255, 0], [255, 255, 0], [255, 0, 0]];

  function colour(t) {
    var scaled = Math.min(0.9999, Math.max(0, t)) * (RAMP.length - 1);
    var i = Math.floor(scaled), f = scaled - i, a = RAMP[i], b = RAMP[i + 1];
    return [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f];
  }

  function draw(canvas, points, options) {
    options = options || {};
    var ctx = canvas.getContext('2d');
    var width = canvas.width, height = canvas.height;
    ctx.clearRect(0, 0, width, height);
    if (!points || !points.length) return;

    var max = points.reduce(function (m, p) { return Math.max(m, p.n); }, 0) || 1;
    var radius = options.radius || Math.max(12, width * 0.06);

    // First pass: each point adds darkness; where points overlap it adds up.
    points.forEach(function (p) {
      var x = p.x * width, y = p.y * height;
      var strength = 0.15 + 0.85 * Math.sqrt(p.n / max);
      var gradient = ctx.createRadialGradient(x, y, 0, x, y, radius);
      gradient.addColorStop(0, 'rgba(0,0,0,' + strength.toFixed(3) + ')');
      gradient.addColorStop(1, 'rgba(0,0,0,0)');
      ctx.fillStyle = gradient;
      ctx.fillRect(x - radius, y - radius, radius * 2, radius * 2);
    });

    // Second pass: turn how dark each pixel got into a colour.
    var image = ctx.getImageData(0, 0, width, height), data = image.data;
    var opacity = options.opacity === undefined ? 0.75 : options.opacity;
    for (var i = 0; i < data.length; i += 4) {
      var alpha = data[i + 3];
      if (!alpha) continue;
      var c = colour(alpha / 255);
      data[i] = c[0];
      data[i + 1] = c[1];
      data[i + 2] = c[2];
      data[i + 3] = Math.round(Math.min(255, alpha * 1.6) * opacity);
    }
    ctx.putImageData(image, 0, 0);
  }

  w.insightfyHeatmap = { draw: draw };
})(window);
