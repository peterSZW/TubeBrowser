// Runs in every page the browser shows. It tells the host when the address may
// have changed without a page load (YouTube navigates with the History API) and
// when the page enters or leaves fullscreen. The host re-reads the real URL
// itself, so nothing a page sends here is trusted.
(() => {
  if (window.top !== window) return;

  const tell = (message) => {
    try {
      window.ipc.postMessage(message);
    } catch (_) {}
  };
  const navigated = () => tell('nav');

  for (const method of ['pushState', 'replaceState']) {
    const original = history[method];
    history[method] = function (...args) {
      const result = original.apply(this, args);
      navigated();
      return result;
    };
  }
  window.addEventListener('popstate', navigated);
  window.addEventListener('hashchange', navigated);
  window.addEventListener('yt-navigate-finish', navigated);

  document.addEventListener('fullscreenchange', () => {
    tell(document.fullscreenElement ? 'fs:1' : 'fs:0');
  });
})();
