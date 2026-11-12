// oxi_feed client behaviour: htmx CSRF header, toasts, reader selection and
// keyboard shortcuts, mobile panes and history, touch gestures, sidebar
// state, theme cycle, busy forms, list filters, confirmations and the
// service worker. No dependencies besides htmx.
(function () {
  "use strict";

  var csrfMeta = document.querySelector('meta[name="csrf-token"]');
  var csrfToken = csrfMeta ? csrfMeta.getAttribute("content") : "";
  var root = document.documentElement;

  function store(key, value) {
    try {
      if (value === null) window.localStorage.removeItem(key);
      else window.localStorage.setItem(key, value);
    } catch (_) {}
  }
  function load(key) {
    try { return window.localStorage.getItem(key); } catch (_) { return null; }
  }

  // Fixed panes and the reader height use --header-h. It follows the real
  // header, which grows when the mobile search row opens.
  var siteHeader = document.querySelector("body > header");
  if (siteHeader && "ResizeObserver" in window) {
    new ResizeObserver(function () {
      root.style.setProperty("--header-h", siteHeader.offsetHeight + "px");
    }).observe(siteHeader);
  }

  // Installable app with an offline page (see /sw.js).
  if ("serviceWorker" in navigator) {
    window.addEventListener("load", function () {
      navigator.serviceWorker.register("/sw.js").catch(function () {});
    });
  }
  // Reload buttons: installed apps have no browser chrome, and the offline
  // page retries this way.
  document.addEventListener("click", function (event) {
    if (event.target.closest("[data-reload]")) window.location.reload();
  });

  // Every htmx request carries the session CSRF token.
  document.addEventListener("htmx:configRequest", function (event) {
    if (csrfToken) event.detail.headers["X-CSRF-Token"] = csrfToken;
  });

  // ---------------------------------------------------------------- toasts

  var toasts = document.getElementById("toasts");
  function dismiss(toast) {
    if (!toast || !toast.parentNode) return;
    toast.classList.add("is-leaving");
    window.setTimeout(function () { if (toast.parentNode) toast.parentNode.removeChild(toast); }, 200);
  }
  function arm(toast) {
    window.setTimeout(function () { dismiss(toast); }, 5000);
  }
  function showToast(kind, message) {
    if (!toasts || !message) return;
    var toast = document.createElement("div");
    toast.className = "toast toast-" + (kind || "info");
    toast.setAttribute("data-toast", "");
    var text = document.createElement("span");
    text.className = "min-w-0 flex-1";
    text.textContent = message;
    var close = document.createElement("button");
    close.type = "button";
    close.className = "toast-close";
    close.setAttribute("data-toast-close", "");
    close.setAttribute("aria-label", "Dismiss");
    close.textContent = "✕";
    toast.appendChild(text);
    toast.appendChild(close);
    toasts.appendChild(toast);
    arm(toast);
  }
  Array.prototype.forEach.call(document.querySelectorAll("[data-toast]"), arm);
  document.addEventListener("click", function (event) {
    var close = event.target.closest("[data-toast-close]");
    if (close) dismiss(close.closest("[data-toast]"));
  });
  // Raised by `HX-Trigger: {"toast": {...}}` responses.
  document.body.addEventListener("toast", function (event) {
    var detail = event.detail || {};
    showToast(detail.kind, detail.message);
  });
  document.addEventListener("htmx:responseError", function (event) {
    var status = event.detail.xhr ? event.detail.xhr.status : 0;
    showToast("danger", status === 403 ? "Your session expired — reload the page." : "Something went wrong (HTTP " + status + ").");
  });
  document.addEventListener("htmx:sendError", function () {
    showToast("danger", "The server is not reachable.");
  });

  // --------------------------------------------------------- forms & lists

  // Forms with data-confirm ask before submitting (htmx forms use
  // hx-confirm instead).
  document.addEventListener("submit", function (event) {
    var form = event.target;
    if (!form.getAttribute || form.hasAttribute("hx-post")) return;
    var message = form.getAttribute("data-confirm");
    if (message && !window.confirm(message)) event.preventDefault();
  }, true);

  // Slow forms (autodiscovery, imports) disable their button while waiting.
  document.addEventListener("submit", function (event) {
    var form = event.target;
    if (event.defaultPrevented || !form.hasAttribute || !form.hasAttribute("data-busy")) return;
    var button = form.querySelector('button[type="submit"], button:not([type])');
    if (!button) return;
    button.disabled = true;
    button.setAttribute("aria-busy", "true");
    button.textContent = form.getAttribute("data-busy");
  });

  // Client-side filter over long lists: <input data-filter-list="#list">
  // matches the list items' data-filter-text.
  document.addEventListener("input", function (event) {
    var input = event.target;
    if (!input.hasAttribute || !input.hasAttribute("data-filter-list")) return;
    var list = document.querySelector(input.getAttribute("data-filter-list"));
    if (!list) return;
    var needle = input.value.trim().toLowerCase();
    Array.prototype.forEach.call(list.querySelectorAll("[data-filter-text]"), function (item) {
      item.hidden = needle !== "" && item.getAttribute("data-filter-text").indexOf(needle) < 0;
    });
  });

  // ----------------------------------------------------------------- theme

  // Cycles system → light → dark; "system" follows the OS setting.
  var themeLabels = { system: "system", light: "light", dark: "dark" };
  function applyTheme(preference) {
    var dark = preference === "dark" ||
      (preference === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
    root.setAttribute("data-theme", dark ? "dark" : "light");
    root.setAttribute("data-theme-pref", preference);
    var themeColor = document.querySelector('meta[name="theme-color"]');
    if (themeColor) themeColor.setAttribute("content", dark ? "#1b1c1f" : "#ffffff");
    Array.prototype.forEach.call(document.querySelectorAll("[data-theme-toggle]"), function (button) {
      var label = "Colour theme: " + themeLabels[preference];
      button.setAttribute("aria-label", label);
      button.setAttribute("title", label);
    });
  }
  applyTheme(root.getAttribute("data-theme-pref") || "system");
  document.addEventListener("click", function (event) {
    if (!event.target.closest("[data-theme-toggle]")) return;
    var current = root.getAttribute("data-theme-pref") || "system";
    var next = current === "system" ? "light" : current === "light" ? "dark" : "system";
    store("oxi-feed-theme", next === "system" ? null : next);
    applyTheme(next);
  });
  try {
    window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", function () {
      if ((root.getAttribute("data-theme-pref") || "system") === "system") applyTheme("system");
    });
  } catch (_) {}

  // ---------------------------------------------------- header & sidebar

  var mobileSearch = document.getElementById("mobile-search");
  function openMobileSearch() {
    if (!mobileSearch) return false;
    mobileSearch.hidden = false;
    var toggle = document.querySelector("[data-search-toggle]");
    if (toggle) toggle.setAttribute("aria-expanded", "true");
    var input = mobileSearch.querySelector("input");
    if (input) input.focus();
    return true;
  }
  document.addEventListener("click", function (event) {
    if (!event.target.closest("[data-search-toggle]") || !mobileSearch) return;
    if (mobileSearch.hidden) openMobileSearch();
    else {
      mobileSearch.hidden = true;
      event.target.closest("[data-search-toggle]").setAttribute("aria-expanded", "false");
    }
  });

  var sidebar = document.getElementById("sidebar");
  var backdrop = document.querySelector("[data-sidebar-backdrop]");
  function setSidebar(open) {
    if (!sidebar) return;
    sidebar.classList.toggle("-translate-x-full", !open);
    if (backdrop) backdrop.classList.toggle("hidden", !open);
    var toggle = document.querySelector("[data-sidebar-toggle]");
    if (toggle) toggle.setAttribute("aria-expanded", open ? "true" : "false");
  }
  document.addEventListener("click", function (event) {
    if (event.target.closest("[data-sidebar-toggle]")) {
      setSidebar(sidebar && sidebar.classList.contains("-translate-x-full"));
    } else if (event.target.closest("[data-sidebar-backdrop]")) {
      setSidebar(false);
    }
  });

  // Collapsed categories survive sidebar refreshes and reloads.
  var COLLAPSED = "oxi-feed-collapsed";
  function collapsed() {
    var raw = load(COLLAPSED);
    return raw ? raw.split(",") : [];
  }
  function restoreSidebar() {
    if (!sidebar) return;
    var closed = collapsed();
    Array.prototype.forEach.call(sidebar.querySelectorAll("details[data-category]"), function (details) {
      details.open = closed.indexOf(details.getAttribute("data-category")) < 0;
    });
    var nav = sidebar.querySelector("[data-total-unread]");
    if (nav) {
      var total = parseInt(nav.getAttribute("data-total-unread"), 10) || 0;
      var base = document.title.replace(/^\(\d+\) /, "");
      document.title = (total > 0 ? "(" + total + ") " : "") + base;
    }
  }
  document.addEventListener("toggle", function (event) {
    var details = event.target;
    if (!details.matches || !details.matches("#sidebar details[data-category]")) return;
    var id = details.getAttribute("data-category");
    var closed = collapsed().filter(function (other) { return other !== id; });
    if (!details.open) closed.push(id);
    store(COLLAPSED, closed.length ? closed.join(",") : null);
  }, true);
  var sidebarScroll = 0;
  document.addEventListener("htmx:beforeSwap", function (event) {
    if (event.detail.target === sidebar) sidebarScroll = sidebar.scrollTop;
  });
  document.addEventListener("htmx:afterSwap", function (event) {
    if (event.detail.target === sidebar) {
      restoreSidebar();
      sidebar.scrollTop = sidebarScroll;
    }
  });
  restoreSidebar();

  // Shortcuts dialog.
  var shortcuts = document.getElementById("shortcuts");
  function toggleShortcuts() {
    if (!shortcuts || typeof shortcuts.showModal !== "function") return;
    if (shortcuts.open) shortcuts.close();
    else shortcuts.showModal();
  }

  // ---------------------------------------------------------------- reader

  var list = document.getElementById("entry-list");
  var pane = document.getElementById("entry-pane");
  var overlay = window.matchMedia("(max-width: 1023px)");
  var reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)");

  function items() {
    return list ? Array.prototype.slice.call(list.querySelectorAll(".entry-item")) : [];
  }
  // Id of the selected entry: list items are replaced by out-of-band swaps,
  // so the selection is re-applied after every htmx update.
  var selectedId = null;
  function selected() {
    return list ? list.querySelector(".entry-item.is-selected") : null;
  }
  function markSelected() {
    if (!list || !selectedId) return;
    items().forEach(function (other) {
      other.classList.toggle("is-selected", other.getAttribute("data-entry-id") === selectedId);
    });
  }
  function select(item, open) {
    if (!item) return;
    selectedId = item.getAttribute("data-entry-id");
    markSelected();
    item.scrollIntoView({ block: "nearest" });
    if (open) htmx.trigger(item, "click");
  }
  function paneOpen() {
    return pane && !pane.classList.contains("hidden");
  }

  // On phones the entry pane covers the list: opening it pushes a history
  // entry so Back (or the swipe gesture) closes it again.
  var pushedPane = false;
  function showPane(show) {
    if (!pane) return;
    pane.classList.toggle("hidden", !show);
    if (!show) {
      var item = selected();
      if (item && overlay.matches) item.focus({ preventScroll: true });
    }
  }
  function closePane() {
    if (pushedPane) history.back(); // popstate hides the pane
    else showPane(false);
  }
  window.addEventListener("popstate", function () {
    if (pushedPane) {
      pushedPane = false;
      showPane(false);
    }
  });

  function move(step) {
    var all = items();
    if (!all.length) return;
    var index = all.indexOf(selected());
    if (index === all.length - 1 && step > 0) {
      // At the end: wait for the next page (usually already on its way),
      // then continue.
      var more = list.querySelector("[data-load-more]");
      if (more) {
        list.addEventListener("htmx:afterSettle", function next() {
          list.removeEventListener("htmx:afterSettle", next);
          move(step);
        });
        loadMore(more);
      }
      return;
    }
    var position = index < 0 ? 0 : Math.min(Math.max(index + step, 0), all.length - 1);
    var target = all[position];
    if (target !== all[index]) select(target, true);
    // Reading with the keyboard: fetch the next page before reaching it.
    if (step > 0 && all.length - 1 - position < READ_AHEAD_ITEMS) loadMore();
  }

  // Infinite scroll. The next page is requested well before the end of the
  // list comes into view, so scrolling normally never shows the
  // placeholder; a failed request offers a retry instead of a dead end.
  var READ_AHEAD_ITEMS = 10;
  function loadMore(more) {
    more = more || (list && list.querySelector("[data-load-more]"));
    if (!more) return;
    if (more.classList.contains("is-failed")) showLoadMoreFailed(more, false);
    htmx.trigger(more, "load-more"); // hx-sync drops repeats while in flight
  }
  function showLoadMoreFailed(more, failed) {
    more.classList.toggle("is-failed", failed);
    more.querySelectorAll(".entry-skeleton").forEach(function (row) {
      row.classList.toggle("hidden", failed);
    });
    var message = more.querySelector("[data-load-more-failed]");
    if (message) message.classList.toggle("hidden", !failed);
    var label = more.querySelector("[data-load-more-label]");
    if (label) label.textContent = failed ? "Loading more entries failed." : "Loading more entries…";
  }
  var moreObserver = null;
  // Automatic loads since the list last scrolled. A list that does not
  // scroll (a broken layout, a very tall screen) keeps the next sentinel in
  // view, which would otherwise load the whole stream page after page.
  var MAX_UNSCROLLED_LOADS = 2;
  var unscrolledLoads = 0;
  var waitingMore = null;
  function autoLoad(more) {
    if (unscrolledLoads >= MAX_UNSCROLLED_LOADS) {
      waitingMore = more; // loaded once the user scrolls
      return;
    }
    unscrolledLoads += 1;
    loadMore(more);
  }
  function observeMore() {
    var more = moreObserver && list.querySelector("[data-load-more]");
    if (more && !observed.has(more)) { observed.add(more); moreObserver.observe(more); }
  }
  function loadMoreFailed(event) {
    var more = event.detail.elt;
    if (more && more.matches && more.matches("[data-load-more]")) showLoadMoreFailed(more, true);
  }
  function clickInPane(selector) {
    var button = pane && pane.querySelector(selector);
    if (button) button.click();
  }
  function stepFeed(step) {
    if (!sidebar) return;
    var links = Array.prototype.slice.call(sidebar.querySelectorAll("a.side-link[href^='/feeds/']"));
    if (!links.length) return;
    var index = links.findIndex(function (link) { return link.classList.contains("is-active"); });
    var target = index < 0 ? links[step > 0 ? 0 : links.length - 1] : links[index + step];
    if (target) window.location.href = target.href;
  }

  // Called whenever new entry content is in the pane (htmx swap or a
  // prefetched copy).
  function paneSwapped() {
    var wasOpen = paneOpen();
    showPane(true);
    pane.scrollTop = 0;
    keyScroll = null;
    var open = pane.querySelector("[data-open-entry]");
    if (!open) return;
    var id = open.getAttribute("data-open-entry");
    selectedId = id;
    markSelected();
    if (overlay.matches) {
      if (!pushedPane) {
        history.pushState({ entry: id }, "", "#entry-" + id);
        pushedPane = true;
      } else if (wasOpen) {
        history.replaceState({ entry: id }, "", "#entry-" + id);
      }
      var heading = pane.querySelector("[data-entry-heading]");
      if (heading) heading.focus({ preventScroll: true });
    }
    // Keyboard reading moves forward: have the next entry ready.
    var all = items();
    var next = all[all.indexOf(document.getElementById("item-" + id)) + 1];
    if (next) prefetch(next.getAttribute("data-entry-id"));
  }

  // Prefetch: entries hovered in the list (and the one after the open entry)
  // are fetched without side effects and shown instantly when opened; the
  // read mark is then a separate request.
  var PREFETCH_TTL = 60000;
  var prefetched = new Map();
  function prefetch(id) {
    if (!id) return;
    var cached = prefetched.get(id);
    if (cached && Date.now() - cached.at < PREFETCH_TTL) return;
    prefetched.set(id, { at: Date.now(), html: null });
    fetch("/entries/" + id + "?prefetch=1", { headers: { "HX-Request": "true" }, credentials: "same-origin" })
      .then(function (response) { return response.ok ? response.text() : null; })
      .then(function (html) {
        if (html) prefetched.set(id, { at: Date.now(), html: html });
        else prefetched.delete(id);
        if (prefetched.size > 30) prefetched.delete(prefetched.keys().next().value);
      })
      .catch(function () { prefetched.delete(id); });
  }
  function takePrefetched(id) {
    var cached = prefetched.get(id);
    prefetched.delete(id);
    return cached && cached.html && Date.now() - cached.at < PREFETCH_TTL ? cached.html : null;
  }
  function showPrefetched(item, html) {
    pane.innerHTML = html;
    htmx.process(pane);
    paneSwapped();
    if (list.getAttribute("data-mark-on-open") === "1" && item.classList.contains("is-unread")) {
      htmx.ajax("POST", "/entries/" + item.getAttribute("data-entry-id") + "/read", {
        target: "#entry-actions", swap: "innerHTML", values: { value: "1" },
      });
    }
  }

  // Mark read on scroll: unread entries that leave the top of the list are
  // marked read in small batches.
  var scrollQueue = [];
  var scrollTimer = null;
  var observed = new WeakSet();
  var observer = null;
  function flushScrollQueue() {
    scrollTimer = null;
    if (!scrollQueue.length) return;
    var ids = scrollQueue.splice(0, scrollQueue.length);
    var body = new URLSearchParams({ ids: ids.join(",") });
    fetch("/entries/mark-read", {
      method: "POST", body: body, credentials: "same-origin",
      headers: { "X-CSRF-Token": csrfToken, "HX-Request": "true" },
    }).then(function (response) {
      if (response.ok) htmx.trigger(document.body, "counts-changed");
    }).catch(function () {});
  }
  function observeItems() {
    if (!observer) return;
    // Only unread entries can be marked; out-of-band swaps bring changed
    // entries back as new elements, which are looked at again.
    items().forEach(function (item) {
      if (!observed.has(item)) {
        observed.add(item);
        if (item.classList.contains("is-unread")) observer.observe(item);
      }
    });
  }

  if (list && pane) {
    if (list.getAttribute("data-mark-on-scroll") === "1" && "IntersectionObserver" in window) {
      observer = new IntersectionObserver(function (entries) {
        entries.forEach(function (entry) {
          var item = entry.target;
          var top = entry.rootBounds ? entry.rootBounds.top : list.getBoundingClientRect().top;
          if (entry.isIntersecting || entry.boundingClientRect.bottom > top) return;
          observer.unobserve(item);
          if (!item.classList.contains("is-unread")) return;
          item.classList.remove("is-unread");
          var dot = item.querySelector(".bg-accent.rounded-full");
          if (dot) dot.remove();
          scrollQueue.push(item.getAttribute("data-entry-id"));
          prefetched.delete(item.getAttribute("data-entry-id"));
          if (!scrollTimer) scrollTimer = window.setTimeout(flushScrollQueue, 800);
        });
      }, { root: list, threshold: 0 });
      observeItems();
      window.addEventListener("pagehide", flushScrollQueue);
    }
    if ("IntersectionObserver" in window) {
      moreObserver = new IntersectionObserver(function (entries) {
        entries.forEach(function (entry) {
          if (!entry.isIntersecting) return;
          moreObserver.unobserve(entry.target);
          if (!entry.target.classList.contains("is-failed")) autoLoad(entry.target);
        });
      }, { root: list, rootMargin: "0px 0px 150% 0px" });
      list.addEventListener("scroll", function () {
        unscrolledLoads = 0;
        var more = waitingMore;
        waitingMore = null;
        if (more && more.isConnected) autoLoad(more);
      }, { passive: true });
      observeMore();
      document.addEventListener("htmx:afterSettle", observeMore);
    }
    document.addEventListener("htmx:responseError", loadMoreFailed);
    document.addEventListener("htmx:sendError", loadMoreFailed);
    document.addEventListener("htmx:timeout", loadMoreFailed);
    list.addEventListener("click", function (event) {
      var retry = event.target.closest("[data-load-more-retry]");
      if (retry) loadMore(retry.closest("[data-load-more]"));
    });
    var hoverTimer = null;
    var hovered = null;
    // Tracked by entry id: out-of-band swaps replace the hovered element.
    // Touch has no hover: a tap's pointerover arrives right before its click,
    // so prefetching would fetch the opened entry twice.
    list.addEventListener("pointerover", function (event) {
      if (event.pointerType === "touch") return;
      var item = event.target.closest(".entry-item");
      var id = item ? item.getAttribute("data-entry-id") : null;
      if (id === hovered) return;
      hovered = id;
      window.clearTimeout(hoverTimer);
      if (id && id !== selectedId) {
        hoverTimer = window.setTimeout(function () {
          if (id !== selectedId) prefetch(id);
        }, 120);
      }
    });
    document.addEventListener("htmx:beforeRequest", function (event) {
      var elt = event.detail.elt;
      var path = event.detail.requestConfig ? event.detail.requestConfig.path : "";
      if (elt && elt.classList && elt.classList.contains("entry-item") && event.detail.requestConfig.verb === "get") {
        var html = takePrefetched(elt.getAttribute("data-entry-id"));
        if (html) {
          event.preventDefault();
          showPrefetched(elt, html);
          return;
        }
      }
      // Any change to an entry (or a list) makes cached copies stale.
      var changed = /^\/entries\/(\d+)\//.exec(path || "");
      if (changed) prefetched.delete(changed[1]);
      else if (path === "/mark-read") prefetched.clear();
    });
    document.addEventListener("htmx:afterSettle", observeItems);
    list.addEventListener("click", function (event) {
      var item = event.target.closest(".entry-item");
      if (item) select(item, false);
    });
    list.addEventListener("keydown", function (event) {
      if (event.key === "Enter" && event.target.classList.contains("entry-item")) {
        htmx.trigger(event.target, "click");
      }
    });
    document.addEventListener("htmx:beforeRequest", function (event) {
      var elt = event.detail.elt;
      if (event.defaultPrevented) return; // served from the prefetch cache
      if (elt && elt.classList && elt.classList.contains("entry-item")) elt.setAttribute("aria-busy", "true");
    });
    document.addEventListener("htmx:afterRequest", function (event) {
      var elt = event.detail.elt;
      if (elt && elt.removeAttribute) elt.removeAttribute("aria-busy");
    });
    document.addEventListener("htmx:afterSwap", function (event) {
      if (event.detail.target === pane) paneSwapped();
    });
    document.addEventListener("htmx:afterSettle", markSelected);
    pane.addEventListener("click", function (event) {
      if (event.target.closest("[data-close-pane]")) closePane();
      var step = event.target.closest("[data-entry-step]");
      if (step) move(parseInt(step.getAttribute("data-entry-step"), 10));
    });
  }

  // ----------------------------------------------------------------- touch

  function scrollsHorizontally(element, boundary) {
    for (var node = element; node && node !== boundary; node = node.parentElement) {
      if (node.scrollWidth > node.clientWidth + 1) {
        var overflow = window.getComputedStyle(node).overflowX;
        if (overflow === "auto" || overflow === "scroll") return true;
      }
    }
    return false;
  }

  // Swiping an open entry sideways on phones steps to the next (left) or
  // previous (right) entry. The article follows the finger; the toolbar
  // stays put because it is position: fixed there.
  var SWIPE_DISTANCE = 80;
  function setupSwipe() {
    var swipe = null;
    function dragArticle(dx, animate) {
      var article = pane.querySelector("[data-open-entry]");
      if (!article) return;
      Array.prototype.forEach.call(article.children, function (child) {
        if (child.classList.contains("entry-toolbar")) return;
        child.style.transition = animate ? "transform 150ms ease-out" : "";
        child.style.transform = dx ? "translateX(" + dx + "px)" : "";
      });
    }
    pane.addEventListener("pointerdown", function (event) {
      swipe = null;
      if (event.pointerType !== "touch" || !event.isPrimary || !overlay.matches || !paneOpen()) return;
      // Screen edges belong to the system back / forward gestures.
      if (event.clientX < 24 || event.clientX > window.innerWidth - 24) return;
      if (event.target.closest("pre, table, iframe, video, audio, input, textarea, select, .entry-toolbar")) return;
      if (scrollsHorizontally(event.target, pane)) return;
      var selection = window.getSelection ? window.getSelection() : null;
      if (selection && !selection.isCollapsed) return;
      swipe = { x: event.clientX, y: event.clientY, at: Date.now(), dx: 0, locked: false };
    });
    pane.addEventListener("pointermove", function (event) {
      if (!swipe || event.pointerType !== "touch") return;
      var dx = event.clientX - swipe.x;
      var dy = event.clientY - swipe.y;
      if (!swipe.locked) {
        if (Math.abs(dx) < 10 && Math.abs(dy) < 10) return;
        if (Math.abs(dx) < 1.5 * Math.abs(dy)) { swipe = null; return; } // scrolling
        swipe.locked = true;
      }
      swipe.dx = dx;
      if (!reduceMotion.matches) dragArticle(dx * 0.4, false);
    });
    function endSwipe(event) {
      var ended = swipe;
      swipe = null;
      if (!ended || !ended.locked) return;
      dragArticle(0, !reduceMotion.matches);
      var flick = Math.abs(ended.dx) > 40 && Date.now() - ended.at < 250;
      if (event.type === "pointerup" && (Math.abs(ended.dx) > SWIPE_DISTANCE || flick)) {
        move(ended.dx < 0 ? 1 : -1);
      }
    }
    pane.addEventListener("pointerup", endSwipe);
    pane.addEventListener("pointercancel", endSwipe);
  }

  // Pulling the top of the entry list down reloads its first page and the
  // sidebar counts. Touch events, not pointer events: the list is a native
  // scroller, which would take the gesture over and cancel the pointer.
  var PULL_DISTANCE = 70;
  function setupPullToRefresh() {
    var indicator = document.querySelector("[data-ptr]");
    var url = list.getAttribute("data-refresh-url");
    if (!indicator || !url) return;
    var pull = null;
    function setPull(height) {
      indicator.style.height = height ? height + "px" : "";
      indicator.classList.toggle("is-ready", height >= PULL_DISTANCE && !indicator.classList.contains("is-loading"));
    }
    function refresh() {
      indicator.classList.add("is-loading");
      setPull(48);
      prefetched.clear();
      unscrolledLoads = 0;
      waitingMore = null;
      htmx.ajax("GET", url, { target: "#entry-list", swap: "innerHTML" })
        .then(function () { htmx.trigger(document.body, "counts-changed"); }, function () {})
        .then(function () {
          indicator.classList.remove("is-loading");
          setPull(0);
        });
    }
    // The blocking touchmove listener only exists while a touch starts at
    // the top of the list, so ordinary scrolling never waits on it.
    function stopTracking() {
      pull = null;
      list.removeEventListener("touchmove", onPullMove, { passive: false });
    }
    function onPullMove(event) {
      if (!pull) return;
      var dx = event.touches[0].clientX - pull.x;
      var dy = event.touches[0].clientY - pull.y;
      if (dy <= 0 || list.scrollTop > 0 || (!pull.distance && Math.abs(dx) > dy)) {
        if (pull.distance) setPull(0);
        indicator.classList.remove("is-pulling");
        stopTracking();
        return;
      }
      event.preventDefault(); // no native overscroll while pulling
      indicator.classList.add("is-pulling");
      pull.distance = Math.min(dy * 0.5, 110);
      setPull(pull.distance);
    }
    list.addEventListener("touchstart", function (event) {
      stopTracking();
      if (event.touches.length !== 1 || list.scrollTop > 0 || indicator.classList.contains("is-loading")) return;
      pull = { x: event.touches[0].clientX, y: event.touches[0].clientY, distance: 0 };
      list.addEventListener("touchmove", onPullMove, { passive: false });
    }, { passive: true });
    function endPull(event) {
      var ended = pull;
      stopTracking();
      if (!ended) return;
      indicator.classList.remove("is-pulling");
      if (event.type === "touchend" && ended.distance >= PULL_DISTANCE) refresh();
      else setPull(0);
    }
    list.addEventListener("touchend", endPull);
    list.addEventListener("touchcancel", endPull);
  }
  if (list && pane) {
    setupSwipe();
    setupPullToRefresh();
  }

  // Side by side, focus stays in the list after opening an entry (so j/k and
  // Enter keep working); the scrolling keys read the article instead of
  // scrolling the list. Focus inside the pane scrolls it natively.
  function scrollPaneByKey(event) {
    if (!list || !pane || overlay.matches || !paneOpen()) return false;
    if (pane.contains(event.target) || event.target.closest("button, a, summary, dialog")) return false;
    if (!pane.querySelector("[data-open-entry]")) return false;
    var page = pane.clientHeight * 0.9;
    var top = null;
    var by = null;
    switch (event.key) {
      case " ": by = event.shiftKey ? -page : page; break;
      case "PageDown": by = page; break;
      case "PageUp": by = -page; break;
      case "ArrowDown": by = 40; break;
      case "ArrowUp": by = -40; break;
      case "Home": top = 0; break;
      case "End": top = pane.scrollHeight; break;
      default: return false;
    }
    // A smooth scroll still running is cancelled by the next one: repeated
    // presses add up from where the previous one was heading.
    var now = Date.now();
    var base = keyScroll && now - keyScroll.at < 600 ? keyScroll.top : pane.scrollTop;
    if (top === null) top = base + by;
    top = Math.max(0, Math.min(top, pane.scrollHeight - pane.clientHeight));
    keyScroll = { top: top, at: now };
    pane.scrollTo({ top: top, behavior: reduceMotion.matches ? "auto" : "smooth" });
    return true;
  }
  var keyScroll = null;

  document.addEventListener("keydown", function (event) {
    if (event.defaultPrevented || event.ctrlKey || event.metaKey || event.altKey) return;
    var tag = (event.target.tagName || "").toLowerCase();
    if (tag === "input" || tag === "textarea" || tag === "select" || event.target.isContentEditable) {
      if (event.key === "Escape") event.target.blur();
      return;
    }
    if (shortcuts && shortcuts.open) return; // the dialog handles Esc itself
    if (scrollPaneByKey(event)) { event.preventDefault(); return; }
    switch (event.key) {
      case "?": toggleShortcuts(); break;
      case "/": {
        var search = document.querySelector("[data-search-input]");
        if (search && search.offsetParent !== null) search.focus();
        else if (!openMobileSearch()) return;
        break;
      }
      case "r": window.location.reload(); break;
      case "J": stepFeed(1); break;
      case "K": stepFeed(-1); break;
      default: {
        if (!list || !pane) return;
        switch (event.key) {
          case "j": case "n": move(1); break;
          case "k": case "p": move(-1); break;
          case "s": clickInPane("[data-toggle-star]"); break;
          case "m": clickInPane("[data-toggle-read]"); break;
          case "f": clickInPane("[data-toggle-full]"); break;
          case "v": case "o": {
            var link = pane.querySelector("[data-open-original]");
            if (link) window.open(link.href, "_blank", "noopener");
            break;
          }
          case "A": {
            var markAll = document.querySelector("[data-mark-all]");
            if (markAll) markAll.click();
            break;
          }
          case "Escape": if (paneOpen() && overlay.matches) closePane(); else return; break;
          default: return;
        }
      }
    }
    event.preventDefault();
  });
})();
