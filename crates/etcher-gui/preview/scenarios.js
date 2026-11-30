(async () => {
  const sc = window.__scenario;
  const st = state; // app.js top-level binding
  if (sc === 'empty') return;
  await loadImage('/Users/me/Downloads/raspios-trixie-arm64.img.xz');
  if (sc === 'picker') { st.selected = ['/dev/disk4']; openDriveDialog(); pending = ['/dev/disk4', '/dev/disk5']; renderDriveList(); document.getElementById('drive-ok').click(); return; }
  st.selected = ['/dev/disk4', '/dev/disk5']; render();
  if (sc === 'ready') return;
  if (sc === 'flashing') {
    st.phase = 'flashing'; st.stage = 'flashing'; render();
    __mockEmit('flash-state', { type: 'flashing', percentage: 42.7, speed: 38500000, eta: 94, active: 2, failed: 0, position: 2636000000 });
    return;
  }
  if (sc === 'finished') {
    st.phase = 'flashing'; render();
    __mockEmit('flash-done', { bytesWritten: 6174015488, devices: { failed: 1, successful: 1 },
      errors: [{ device: '/dev/disk5', message: 'the target ran out of space after 29360128 bytes' }] });
    __mockEmit('flash-finished', null);
  }
})();
