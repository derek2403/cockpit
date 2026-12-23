// Light or dark, decided before the first paint: trunk puts this script into the head of
// index.html, and the CSP allows it by its hash. The choice is made in src/theme.rs.
(() => {
  const system = matchMedia("(prefers-color-scheme: dark)");
  const bars = { light: "#ffffff", dark: "#1a1a1a" };
  // The last choice made here, while storage does not take it: blocked, or full.
  let unsaved = null;
  const saved = () => {
    try {
      return localStorage.getItem("cockpit.theme") ?? "";
    } catch {
      return "";
    }
  };
  const apply = () => {
    const wanted = unsaved ?? saved();
    const choice = Object.hasOwn(bars, wanted) ? wanted : "";
    const theme = choice || (system.matches ? "dark" : "light");
    document.documentElement.dataset.themeChoice = choice;
    document.documentElement.dataset.theme = theme;
    for (const meta of document.querySelectorAll("meta[name=theme-color]")) {
      meta.content = bars[theme];
    }
    document.querySelector("meta[name=color-scheme]").content = theme;
    dispatchEvent(new Event("cockpit-theme-applied"));
  };
  apply();
  system.addEventListener("change", apply);
  addEventListener("cockpit-theme-chosen", ({ detail }) => {
    unsaved = saved() === detail ? null : detail;
    apply();
  });
  addEventListener("storage", ({ key }) => {
    // Another tab chose, or cleared everything. Drafts are stored with every key pressed.
    if (key === "cockpit.theme" || key === null) {
      unsaved = null;
      apply();
    }
  });
  // A page that was suspended may have missed the choice made in another one.
  addEventListener("pageshow", apply);
  document.addEventListener("visibilitychange", apply);
})();
