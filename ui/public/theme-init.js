// Apply the saved theme before first paint (no light flash in dark
// mode). Mirrors `applyTheme` in src/lib/theme.ts. A file, not an inline
// script, so the panel's Content-Security-Policy allows only 'self'
// scripts (S-L14). Loaded as a classic, blocking script from <head>.
(function () {
  var theme = "system";
  try {
    var saved = localStorage.getItem("setu-theme");
    if (saved === "light" || saved === "dark" || saved === "system") theme = saved;
  } catch (e) {}
  var dark =
    theme === "dark" ||
    (theme === "system" &&
      window.matchMedia &&
      window.matchMedia("(prefers-color-scheme: dark)").matches);
  document.documentElement.classList.toggle("dark", dark);
})();
