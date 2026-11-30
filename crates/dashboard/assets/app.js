// Pumasi dashboard: the little the server-rendered pages need in the
// browser. Local times, copy buttons, live task output and charts, and
// (1.23) the service worker and push notices.
(function () {
  "use strict";

  // <time datetime="...Z"> in the browser's time zone.
  function localTimes(root) {
    root.querySelectorAll("time[datetime]").forEach(function (t) {
      if (t.dataset.local) return;
      t.dataset.local = "1";
      var d = new Date(t.getAttribute("datetime"));
      if (!isNaN(d)) {
        t.title = t.textContent;
        var opts = { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", second: "2-digit" };
        if (d.getFullYear() !== new Date().getFullYear()) opts.year = "numeric";
        t.textContent = d.toLocaleString(document.documentElement.lang || undefined, opts);
      }
    });
    // Chart axes: hours and minutes only.
    root.querySelectorAll("[data-hm]").forEach(function (t) {
      if (t.dataset.local) return;
      t.dataset.local = "1";
      var d = new Date(t.getAttribute("data-hm"));
      if (!isNaN(d)) {
        t.textContent = d.toLocaleTimeString(document.documentElement.lang || undefined, { hour: "2-digit", minute: "2-digit" });
      }
    });
  }

  function copyButtons(root) {
    root.querySelectorAll("[data-copy]").forEach(function (b) {
      if (b.dataset.bound) return;
      b.dataset.bound = "1";
      b.addEventListener("click", function () {
        var box = b.parentElement.querySelector("[data-ticket]");
        if (!box) return;
        box.select();
        var done = function () { b.textContent = "✓"; };
        if (navigator.clipboard) navigator.clipboard.writeText(box.value).then(done, function () {});
        else { document.execCommand("copy"); done(); }
      });
    });
  }

  // A task's stdout and stderr as server-sent events (see jobs.rs).
  function logStreams(root) {
    root.querySelectorAll("[data-log-stream]").forEach(function (sec) {
      if (sec.dataset.bound) return;
      sec.dataset.bound = "1";
      var out = sec.querySelector('[data-log="stdout"]');
      var err = sec.querySelector('[data-log="stderr"]');
      var status = sec.querySelector("[data-log-status]");
      var es = new EventSource(sec.dataset.logStream);
      function append(pre, text) {
        if (!text) return;
        var atEnd = pre.scrollHeight - pre.scrollTop - pre.clientHeight < 40;
        pre.appendChild(document.createTextNode(text));
        if (atEnd) pre.scrollTop = pre.scrollHeight;
      }
      es.addEventListener("chunk", function (e) {
        var c = JSON.parse(e.data);
        if (c.reset) { out.textContent = ""; err.textContent = ""; }
        append(out, c.stdout);
        append(err, c.stderr);
        status.textContent = c.status;
        sec.dataset.attempt = c.attempt;
        if (c.done) {
          es.close();
          sec.dataset.done = "true";
          if (window.htmx) htmx.trigger(document.body, "refresh");
        }
      });
      es.addEventListener("error", function (e) {
        if (e.data) { status.textContent = e.data; es.close(); }
      });
    });
  }

  // A node's charts as server-sent events (1.7, see nodes.rs): each
  // "charts" event is the region's new HTML, sent when a sample arrives.
  function sseRegions(root) {
    root.querySelectorAll("[data-sse]").forEach(function (box) {
      if (box.dataset.bound) return;
      box.dataset.bound = "1";
      var es = new EventSource(box.dataset.sse);
      es.addEventListener("charts", function (e) {
        if (!document.body.contains(box)) { es.close(); return; }
        box.innerHTML = e.data;
        box.dataset.updated = String(Date.now());
        localTimes(box);
      });
      es.addEventListener("error", function () {
        if (!document.body.contains(box)) es.close();
      });
    });
  }

  // Chart axes over several days: the date only.
  function localDates(root) {
    root.querySelectorAll("[data-md]").forEach(function (t) {
      if (t.dataset.local) return;
      t.dataset.local = "1";
      var d = new Date(t.getAttribute("data-md"));
      if (!isNaN(d)) {
        t.textContent = d.toLocaleDateString(document.documentElement.lang || undefined, { month: "short", day: "numeric" });
      }
    });
  }

  // The dashboard as a phone app (1.23): the service worker shows the
  // alerts the control plane pushes. Browsers allow both only on HTTPS
  // or on this machine.
  function worker() {
    if (!("serviceWorker" in navigator) || !window.isSecureContext) return null;
    return navigator.serviceWorker.register("/sw.js").catch(function () { return null; });
  }

  function b64urlBytes(s) {
    var pad = "=".repeat((4 - (s.length % 4)) % 4);
    var raw = atob((s + pad).replace(/-/g, "+").replace(/_/g, "/"));
    var out = new Uint8Array(raw.length);
    for (var i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
    return out;
  }

  function csrfHeaders() {
    try { return JSON.parse(document.body.getAttribute("hx-headers") || "{}"); } catch (_) { return {}; }
  }

  // "Turn on notices on this device" on the Events page: subscribe with
  // the control plane's key, then add the subscription as a webhook.
  function pushButtons(root) {
    root.querySelectorAll("[data-push-key]").forEach(function (box) {
      if (box.dataset.bound) return;
      box.dataset.bound = "1";
      var state = box.querySelector("[data-push-state]");
      var button = box.querySelector("[data-push-on]");
      var say = function (key) { state.textContent = box.dataset[key] || ""; box.dataset.state = key; };
      if (!("serviceWorker" in navigator) || !("PushManager" in window) || !window.isSecureContext) {
        say("msgUnsupported");
        button.disabled = true;
        return;
      }
      navigator.serviceWorker.getRegistration("/").then(function (reg) {
        return reg && reg.pushManager.getSubscription();
      }).then(function (sub) { if (sub) say("msgOn"); }, function () {});
      button.addEventListener("click", function () {
        button.disabled = true;
        say("msgWorking");
        Notification.requestPermission().then(function (perm) {
          if (perm !== "granted") throw new Error("denied");
          return navigator.serviceWorker.register("/sw.js").then(function () { return navigator.serviceWorker.ready; });
        }).then(function (reg) {
          return reg.pushManager.getSubscription().then(function (old) {
            return old || reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: b64urlBytes(box.dataset.pushKey) });
          });
        }).then(function (sub) {
          var j = sub.toJSON();
          var body = new URLSearchParams();
          body.set("name", (box.querySelector("[name=name]") || {}).value || "");
          body.set("endpoint", j.endpoint);
          body.set("p256dh", j.keys.p256dh);
          body.set("auth", j.keys.auth);
          var headers = csrfHeaders();
          headers["Content-Type"] = "application/x-www-form-urlencoded";
          headers["HX-Request"] = "true";
          return fetch("/events/push", { method: "POST", headers: headers, body: body, credentials: "same-origin" });
        }).then(function (r) {
          return r.text().then(function (html) {
            var flash = document.getElementById("flash");
            if (flash) flash.innerHTML = html;
            if (!r.ok) throw new Error("refused");
            say("msgOn");
            if (window.htmx) htmx.trigger(document.body, "push-on");
          });
        }).catch(function (e) {
          say(e && e.message === "denied" ? "msgDenied" : (e && e.message === "refused" ? "msgFailed" : "msgFailed"));
          if (e && e.message !== "denied" && e.message !== "refused") state.textContent += " (" + e + ")";
        }).then(function () { button.disabled = false; });
      });
    });
  }

  function init(root) {
    localTimes(root);
    localDates(root);
    copyButtons(root);
    logStreams(root);
    sseRegions(root);
    pushButtons(root);
  }

  document.addEventListener("DOMContentLoaded", function () {
    worker();
    init(document);
    if (window.htmx) htmx.onLoad(function (elt) { init(elt); });
  });
})();
