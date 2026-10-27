// oxi_feed service worker: makes the app installable and shows an offline
// page when a navigation fails. Served from /sw.js (`assets::service_worker`
// fills in the precache list); not a static asset. Signed-in pages carry CSRF tokens and private data, so
// navigations always go to the network and are never cached.
(function () {
  "use strict";

  var config = self.__OXI_PRECACHE__;
  var PREFIX = "oxi-feed-";
  var CACHE = PREFIX + config.version;

  self.addEventListener("install", function (event) {
    event.waitUntil(
      caches.open(CACHE)
        .then(function (cache) { return cache.addAll(config.urls); })
        .then(function () { return self.skipWaiting(); })
    );
  });

  self.addEventListener("activate", function (event) {
    event.waitUntil(
      caches.keys()
        .then(function (keys) {
          return Promise.all(keys.map(function (key) {
            if (key.indexOf(PREFIX) === 0 && key !== CACHE) return caches.delete(key);
            return null;
          }));
        })
        // Navigations start on the network while the worker boots.
        .then(function () {
          if (self.registration.navigationPreload) return self.registration.navigationPreload.enable();
          return null;
        })
        .then(function () { return self.clients.claim(); })
    );
  });

  self.addEventListener("fetch", function (event) {
    var request = event.request;
    if (request.method !== "GET") return;
    var url = new URL(request.url);
    if (url.origin !== self.location.origin) return;

    // Network only; the offline page when the server is unreachable.
    if (request.mode === "navigate") {
      event.respondWith(Promise.resolve(event.preloadResponse).then(function (preloaded) {
        return preloaded || fetch(request);
      }).catch(function () {
        return caches.match("/offline", { cacheName: CACHE }).then(function (page) {
          return page || Response.error();
        });
      }));
      return;
    }

    // Versioned assets never change: serve them from the cache when present.
    if (url.pathname.indexOf("/static/") === 0 && url.search.indexOf("?v=") === 0) {
      event.respondWith(caches.match(request, { cacheName: CACHE }).then(function (cached) {
        return cached || fetch(request);
      }));
    }
    // Everything else (htmx fragments, icons, the API) goes to the browser.
  });
})();
