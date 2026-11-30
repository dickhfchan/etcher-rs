// Fake Tauri backend for offscreen UI snapshots.
(() => {
  const handlers = {};
  const image = { location: '/Users/me/Downloads/raspios-trixie-arm64.img.xz', name: 'raspios-trixie-arm64.img.xz', is_url: false,
    compression: 'xz', size: 6174015488, size_estimated: false, compressed_size: 1203765432, partition_table: 'MBR', partitions: 2 };
  const drives = [
    { device: '/dev/disk4', description: 'SanDisk Ultra', size: 31914983424, mountpoints: ['/Volumes/bootfs'], is_system: false, is_virtual: false, is_usb: true, is_removable: true, statuses: [], selectable: true, needs_confirmation: false },
    { device: '/dev/disk5', description: 'Samsung PSSD T7', size: 1000204886016, mountpoints: ['/Volumes/T7'], is_system: false, is_virtual: false, is_usb: true, is_removable: true,
      statuses: [{ kind: 'Large', severity: 'warning', message: 'This drive is larger than 128 GB. Make sure it\'s the one you meant' }], selectable: true, needs_confirmation: true },
    { device: '/dev/disk6', description: 'Generic MassStorageClass', size: 2013265920, mountpoints: [], is_system: false, is_virtual: false, is_usb: true, is_removable: true,
      statuses: [{ kind: 'TooSmall', severity: 'error', message: 'This drive is too small for the image' }], selectable: false, needs_confirmation: false },
  ];
  window.__mockEmit = (ev, payload) => (handlers[ev] || []).forEach(f => f({ payload }));
  window.__TAURI__ = {
    core: { invoke: async (cmd) => ({ inspect_image: image, list_drives: drives, autotest: null, pick_image: null })[cmd] ?? null },
    event: { listen: async (ev, f) => { (handlers[ev] ||= []).push(f); return () => {}; } },
  };
})();
