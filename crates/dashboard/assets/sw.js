// Pumasi dashboard service worker (1.23). It shows the alerts the
// control plane pushes to this browser (Web Push: the push service hands
// over the notice the control plane encrypted for this subscription) and
// opens the Events page when one is tapped. It caches nothing: every page
// still comes from the dashboard.
"use strict";

self.addEventListener("install", function () {
  self.skipWaiting();
});

self.addEventListener("activate", function (e) {
  e.waitUntil(self.clients.claim());
});

self.addEventListener("push", function (e) {
  var n = {};
  try {
    n = e.data ? e.data.json() : {};
  } catch (_) {
    n = { body: e.data ? e.data.text() : "" };
  }
  var firing = n.status === "firing";
  e.waitUntil(
    self.registration.showNotification(n.title || "Pumasi", {
      body: n.body || "",
      // One notice per alert and subject: firing again or resolving
      // replaces it.
      tag: n.tag || undefined,
      renotify: !!n.tag,
      icon: "/static/icon-192.png",
      badge: "/static/icon-192.png",
      requireInteraction: firing && n.level === "critical",
      timestamp: n.unix ? n.unix * 1000 : Date.now(),
      data: { url: n.url || "/events" },
    })
  );
});

self.addEventListener("notificationclick", function (e) {
  e.notification.close();
  var path = (e.notification.data && e.notification.data.url) || "/events";
  var url = new URL(path, self.location.origin).href;
  e.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then(function (list) {
      for (var i = 0; i < list.length; i++) {
        var c = list[i];
        if (c.url.indexOf(self.location.origin) === 0 && "focus" in c) {
          if ("navigate" in c) c.navigate(url);
          return c.focus();
        }
      }
      return self.clients.openWindow(url);
    })
  );
});
