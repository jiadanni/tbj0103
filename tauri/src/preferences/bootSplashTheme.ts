// Read persisted theme/accent so the splash matches the user's chosen theme,
// avoiding a white flash while the React bundle initializes.
try {
  const raw = localStorage.getItem("aetherium-settings");
  if (raw) {
    const parsed = JSON.parse(raw);
    const s = parsed && parsed.state ? parsed.state : parsed;
    const theme = (s && s.theme) || "system";
    const accent = (s && s.accentColor) || "#007AFF";
    let bg = "#ffffff";
    let fg = "#1a1a1a";
    if (theme === "system") {
      const dark = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
      if (dark) {
        bg = "#18181b";
        fg = "#f4f4f5";
      }
    } else if (theme === "dark") {
      bg = "#18181b";
      fg = "#f4f4f5";
    } else if (theme === "sepia") {
      bg = "#f4ecd8";
      fg = "#2a1810";
    } else if (theme === "hacker") {
      bg = "#0a0f0a";
      fg = "#00ff41";
    } else if (theme === "noir") {
      bg = "#0e0e0e";
      fg = "#f8f9fa";
    }
    const root = document.documentElement.style;
    root.setProperty("--__boot-bg", bg);
    root.setProperty("--__boot-fg", fg);
    root.setProperty("--__boot-accent", accent);
  }
} catch {
  /* ignore */
}
