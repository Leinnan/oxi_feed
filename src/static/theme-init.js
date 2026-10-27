// Applies the stored colour theme before first paint to avoid a flash.
// `data-theme-pref` keeps the choice (system, light, dark) for the toggle.
(function () {
  "use strict";
  var preference = "system";
  try {
    var stored = window.localStorage.getItem("oxi-feed-theme");
    if (stored === "light" || stored === "dark") preference = stored;
  } catch (_) {}
  var dark = preference === "dark" ||
    (preference === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
  document.documentElement.setAttribute("data-theme", dark ? "dark" : "light");
  document.documentElement.setAttribute("data-theme-pref", preference);
  // Browser and installed-app chrome match the header (--color-panel).
  var themeColor = document.querySelector('meta[name="theme-color"]');
  if (themeColor) themeColor.setAttribute("content", dark ? "#1b1c1f" : "#ffffff");
})();
