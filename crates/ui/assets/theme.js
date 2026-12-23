// Light or dark, decided before the first paint: trunk puts this script into the head of
// index.html, and the CSP allows it by its hash. The choice is made in src/theme.rs.
(() => {
  const system = matchMedia("(prefers-color-scheme: dark)");
  const bars = { light: "#ffffff", dark: "#1a1a1a" };
  const apply = () => {
    let choice = null;
    try {
      choice = localStorage.getItem("cockpit.theme");
    } catch {
      // Without storage the page follows the system.
    }
    const theme = Object.hasOwn(bars, choice) ? choice : system.matches ? "dark" : "light";
    document.documentElement.dataset.theme = theme;
    for (const meta of document.querySelectorAll("meta[name=theme-color]")) {
      meta.content = bars[theme];
    }
    document.querySelector("meta[name=color-scheme]").content = theme;
    dispatchEvent(new Event("cockpit-theme-applied"));
  };
  apply();
  system.addEventListener("change", apply);
  addEventListener("cockpit-theme-chosen", apply);
  addEventListener("storage", apply);
  // A page that was suspended may have missed the choice made in another one.
  addEventListener("pageshow", apply);
  document.addEventListener("visibilitychange", apply);
})();
