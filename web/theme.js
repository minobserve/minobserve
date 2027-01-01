// A file of its own, which the page waits for, so that it never shows the wrong theme first.
try {
  const theme = localStorage.getItem("theme");
  if (theme === "light" || theme === "dark") document.documentElement.dataset.theme = theme;
} catch {
  // the browser forbids to keep anything, so the theme is that of the system
}
