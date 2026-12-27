/* ---------------- mplay (self-hosted media library) ---------------- */
(function(){
  let mplayEndpoint = 'http://127.0.0.1:8737';
  function mplayApply(ep, reload){
    mplayEndpoint = ep || mplayEndpoint;
    const input = $('mplay-endpoint'); if (input && document.activeElement !== input) input.value = mplayEndpoint;
    const open = $('mplay-open'); if (open) open.href = mplayEndpoint;
    const cur = $('mplay-current'); if (cur) cur.textContent = mplayEndpoint;
    if (reload) { const f = $('mplay-frame'); if (f) f.src = mplayEndpoint + '/?sd=' + Date.now(); }
  }
  function mplaySetStatus(ok, msg){
    const row = $('mplay-status-row'); if (!row) return;
    row.innerHTML = `<span class="badge ${ok ? 'g' : 'a'}">${esc(msg)}</span>`;
  }
  window.mplayLoad = async (reload) => {
    try {
      const out = await call('mplay', 'status');
      mplayApply(out && out.endpoint, reload !== false);
      mplaySetStatus(true, t('mplay.loaded'));
    } catch (e) {
      mplaySetStatus(false, e.message || String(e));
    }
  };
  window.mplaySaveEndpoint = async () => {
    const v = ($('mplay-endpoint').value || '').trim();
    if (!v) { toast(t('mplay.empty'), 'err'); return; }
    try {
      const out = await call('mplay', 'endpoint', v);
      mplayApply(out && out.endpoint, true);
      mplaySetStatus(true, t('mplay.saved'));
      toast(t('mplay.saved'), 'ok');
    } catch (e) { toast(e.message || String(e), 'err'); }
  };
  window.mplayResetEndpoint = async () => {
    try {
      const out = await call('mplay', 'reset');
      mplayApply(out && out.endpoint, true);
      mplaySetStatus(true, t('mplay.saved'));
    } catch (e) { toast(e.message || String(e), 'err'); }
  };
  window.mplayReload = () => mplayLoad(true);

  SD.on({ show: async () => { await mplayLoad(true); } });
})();
