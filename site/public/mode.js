(() => {
  try {
    const saved = localStorage.getItem('equinox-mode');
    if (saved === 'day' || saved === 'equinox' || saved === 'night') {
      document.documentElement.dataset.mode = saved;
    }
  } catch {
    // Ignore storage restriction
  }
})();
