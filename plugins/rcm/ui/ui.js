/* ---------------- Remote Connect Manager (rcm) ---------------- */
(function(){
  let rcmEndpoint = 'http://127.0.0.1:8088';
  function rcmApply(ep, reload){
    rcmEndpoint = ep || rcmEndpoint;
    const input = $('rcm-endpoint'); if (input && document.activeElement !== input) input.value = rcmEndpoint;
    const open = $('rcm-open'); if (open) open.href = rcmEndpoint;
    const cur = $('rcm-current'); if (cur) cur.textContent = rcmEndpoint;
    if (reload) { const f = $('rcm-frame'); if (f) f.src = rcmEndpoint + '/?sd=' + Date.now(); }
  }
  function rcmSetStatus(ok, msg){
    const row = $('rcm-status-row'); if (!row) return;
    row.innerHTML = `<span class="badge ${ok ? 'g' : 'a'}">${esc(msg)}</span>`;
  }
  window.rcmLoad = async (reload) => {
    try {
      const out = await call('rcm', 'status');
      rcmApply(out && out.endpoint, reload !== false);
      rcmSetStatus(true, t('rcm.loaded'));
    } catch (e) {
      rcmSetStatus(false, e.message || String(e));
    }
  };
  window.rcmSaveEndpoint = async () => {
    const v = ($('rcm-endpoint').value || '').trim();
    if (!v) { toast(t('rcm.empty'), 'err'); return; }
    try {
      const out = await call('rcm', 'endpoint', v);
      rcmApply(out && out.endpoint, true);
      rcmSetStatus(true, t('rcm.saved'));
      toast(t('rcm.saved'), 'ok');
    } catch (e) { toast(e.message || String(e), 'err'); }
  };
  window.rcmResetEndpoint = async () => {
    try {
      const out = await call('rcm', 'reset');
      rcmApply(out && out.endpoint, true);
      rcmSetStatus(true, t('rcm.saved'));
    } catch (e) { toast(e.message || String(e), 'err'); }
  };
  window.rcmReload = () => rcmLoad(true);

  /* ================= 子模块界面生命周期 ================= */
  SD.on({ show: async () => { await rcmLoad(true); } });
})();
