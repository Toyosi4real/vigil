// Runs before the page is first drawn, so that it never flashes in the other theme. Until someone picks a theme with the
// button, it follows the system's light or dark setting.
document.documentElement.dataset.theme = localStorage.getItem("vigil-theme") || (matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark");
