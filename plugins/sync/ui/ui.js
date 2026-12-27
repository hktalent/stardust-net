/* ---------------- 同步 ---------------- */
(() => { const d = { folders:[], status:[] }; for (const k of Object.keys(d)) if (state.sync[k] === undefined) state.sync[k] = d[k]; })();
async function refreshSync(){
  try{
    const [list, st] = await Promise.all([call('sync','list'), call('sync','status')]);
    state.sync.folders = list.folders || [];
    const stMap = {}; (st.folders||[]).forEach(f => stMap[f.id] = f);
    $('sync-summary').textContent = state.sync.folders.length ? `${t('sync.count',{n:state.sync.folders.length})} · ${t('sync.interval',{n:st.scan_interval_s})}` : '';
    $('sync-list').innerHTML = state.sync.folders.length ? `<table><thead><tr><th>${t('sync.col.folder')}</th><th>${t('sync.col.path')}</th><th>${t('sync.col.state')}</th><th>${t('sync.col.files')}</th><th>${t('sync.col.peers')}</th><th>${t('sync.col.actions')}</th></tr></thead><tbody>${
      state.sync.folders.map(f => {
        const s = stMap[f.id] || {};
        const peers = (s.peers_online||[]).map(p => `<span class="badge g" title="${esc(p)}">${esc(short(p))}</span>`).join(' ') || `<span class="dim">${t('sync.noPeers')}</span>`;
        return `<tr><td><b>${esc(f.id)}</b><div class="mono dim">${esc(f.topic.slice(0,16))}…</div></td><td class="mono">${esc(f.path)}</td>
        <td>${f.enabled?`<span class="badge g">${t('sync.syncing')}</span>`:`<span class="badge a">${t('sync.paused')}</span>`}${s.waiting_downloads?`<span class="badge a">${t('sync.downloading',{n:s.waiting_downloads})}</span>`:''}</td>
        <td>${t('sync.filesN',{n: s.files??'–'})} / ${fmtSize(s.bytes||0)}${s.tombstones?`<div class="sm dim">${t('sync.deletedN',{n:s.tombstones})}</div>`:''}</td><td>${peers}</td>
        <td><div class="row"><button class="sm" onclick="syncNow(decodeURIComponent('${q(f.id)}'))">${t('sync.now')}</button>
        <button class="sm" onclick="toggleFolder(decodeURIComponent('${q(f.id)}'), ${f.enabled?'false':'true'})">${f.enabled?t('sync.pause'):t('sync.resume')}</button>
        <button class="sm danger" onclick="removeFolder(decodeURIComponent('${q(f.id)}'))">${t('sync.remove')}</button></div></td></tr>`;
      }).join('')
    }</tbody></table>` : `<div class="empty">${t('sync.empty')}</div>`;
  }catch(e){ toast(e.message,'err'); }
}
window.addFolder = async () => {
  const path = $('sy-path').value.trim(); const id = $('sy-id').value.trim(); const secret = $('sy-secret').value;
  if(!path || !id || !secret){ toast(t('sync.needAll'),'err'); return; }
  const args = ['add', path, '--id', id, '--secret', secret];
  const ign = $('sy-ignore').value.trim(); if(ign) args.push('--ignore', ign);
  try{
    const r = await call('sync','add',...args);
    toast(t('sync.added',{id:r.id, path:r.path}), 'ok');
    $('sy-secret').value=''; $('sy-path').value=''; $('sy-ignore').value='';
    await refreshSync();
  }catch(e){ toast(e.message,'err'); }
};
window.removeFolder = async (id) => { if(!confirm(t('sync.removeConfirm',{id}))) return; try{ await call('sync','remove', id); toast(t('sync.removed',{id}),'ok'); await refreshSync(); }catch(e){ toast(e.message,'err'); } };
window.toggleFolder = async (id, enable) => { try{ await call('sync', enable?'resume':'pause', id); toast(enable?t('sync.resumed',{id}):t('sync.pausedToast',{id}),'ok'); await refreshSync(); }catch(e){ toast(e.message,'err'); } };
window.syncNow = async (id) => { try{ await call('sync','now', id || ''); toast(t('sync.triggered'),'ok'); await refreshSync(); }catch(e){ toast(e.message,'err'); } };

/* ================= 子模块界面生命周期 ================= */
let __sdAlive = true;
SD.on({
  show: async () => { await refreshSync(); },
  destroy: () => { __sdAlive = false; },
  event: (topic) => { if (topic.startsWith('sync/event') && state.view === 'sync') refreshSync(); },
});
setInterval(() => { if (!__sdAlive || document.hidden || state.view !== 'sync') return; refreshSync().catch(()=>{}); }, 6000);
