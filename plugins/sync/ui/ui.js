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
        <td>${f.enabled?`<span class="badge g">${t('sync.syncing')}</span>`:`<span class="badge a">${t('sync.paused')}</span>`} <select style="width:auto;padding:2px 4px;font-size:12px" onchange="setMode(decodeURIComponent('${q(f.id)}'), this.value)" title="${esc(t('sync.modeTip'))}"><option value="both" ${f.mode==='both'?'selected':''}>${t('sync.modeBoth')}</option><option value="send-only" ${f.mode==='send-only'?'selected':''}>${t('sync.modeSend')}</option><option value="receive-only" ${f.mode==='receive-only'?'selected':''}>${t('sync.modeRecv')}</option></select>${(f.trusted&&f.trusted.length)?`<span class="badge" title="${esc(f.trusted.join(', '))}">${t('sync.trustedN',{n:f.trusted.length})}</span>`:''}${s.waiting_downloads?`<span class="badge a">${t('sync.downloading',{n:s.waiting_downloads})}</span>`:''}</td>
        <td>${t('sync.filesN',{n: s.files??'–'})} / ${fmtSize(s.bytes||0)}${s.tombstones?`<div class="sm dim">${t('sync.deletedN',{n:s.tombstones})}</div>`:''}${(s.conflicts&&s.conflicts.length)?`<div class="sm" style="margin-top:4px"><span class="badge a" title="${esc(s.conflicts.map(c=>c.rel).join('\n'))}">⚠ 冲突副本 ${s.conflicts.length}</span>${s.conflicts.slice(0,3).map(c=>`<div class="mono dim" title="${esc(c.rel)}" style="max-width:220px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(c.rel)}</div>`).join('')}${s.conflicts.length>3?`<div class="dim">… +${s.conflicts.length-3}</div>`:''}</div>`:''}</td><td>${peers}</td>
        <td><div class="row"><button class="sm" onclick="syncNow(decodeURIComponent('${q(f.id)}'))">${t('sync.now')}</button>
        <button class="sm ghost" onclick="openVersions(decodeURIComponent('${q(f.id)}'))" title="${esc(t('sync.versionsTip'))}">📜 ${(f.versions||0) ? f.versions : ''}</button>
        <button class="sm ghost" onclick="openSyncSettings(decodeURIComponent('${q(f.id)}'))" title="${esc(t('sync.settingsTip'))}">⚙</button>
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
window.setMode = async (id, mode) => { try{ const r = await call('sync','mode', id, mode); toast(t('sync.modeSet',{mode:r.mode}),'ok'); await refreshSync(); }catch(e){ toast(e.message,'err'); } };
/* ---- 高级设置浮层：选择性同步 / 版本保留 / 限速 / 全球发现与会合中继 / 校验 ---- */
let __sySetFolder = '';
window.closeSyncSettings = () => { const m = $('sy-set-dlg'); if(m) m.hidden = true; };
window.openSyncSettings = async (id) => {
  __sySetFolder = id;
  const f = (state.sync.folders || []).find(x => x.id === id) || {};
  const m = $('sy-set-dlg'); if(m.parentNode !== document.body) document.body.appendChild(m);
  $('sy-set-title').textContent = t('sync.settingsTitle', { id });
  $('sy-set-select').value = (f.selected || []).join(', ');
  $('sy-set-days').value = f.max_age_days || 0;
  $('sy-set-mb').value = f.max_bytes ? Math.round(f.max_bytes / 1048576) : 0;
  $('sy-set-kbps').value = f.limit_kbps || 0;
  $('sy-set-discover').checked = !!f.discover;
  $('sy-set-relay').checked = !!f.relay;
  $('sy-set-result').textContent = '';
  m.hidden = false;
};
window.saveSyncSettings = async () => {
  const id = __sySetFolder; const R = $('sy-set-result');
  try{
    const sel = $('sy-set-select').value.split(',').map(x => x.trim()).filter(Boolean);
    await call('sync', 'select', id, '--set', sel.join(','));
    const days = Math.max(0, parseInt($('sy-set-days').value || '0', 10) || 0);
    const mb = Math.max(0, parseInt($('sy-set-mb').value || '0', 10) || 0);
    const kbps = Math.max(0, parseInt($('sy-set-kbps').value || '0', 10) || 0);
    await call('sync', 'retention', id, '--days', String(days), '--bytes', String(mb * 1048576));
    await call('sync', 'limit', id, '--kbps', String(kbps));
    await call('sync', 'discover', id, $('sy-set-discover').checked ? 'on' : 'off');
    await call('sync', 'relay', id, $('sy-set-relay').checked ? 'on' : 'off');
    R.textContent = t('sync.saved');
    toast(t('sync.saved'), 'ok');
    await refreshSync();
  }catch(e){ R.textContent = e.message; toast(e.message, 'err'); }
};
window.verifySyncFolder = async () => {
  try{
    const r = await call('sync', 'verify', __sySetFolder);
    $('sy-set-result').textContent = r.ok ? t('sync.verifyOk', { n: r.checked }) : t('sync.verifyFail', { n: (r.errors || []).length }) + ' ' + JSON.stringify((r.errors || []).slice(0, 3));
    toast(r.ok ? t('sync.verifyOk', { n: r.checked }) : t('sync.verifyFail', { n: (r.errors || []).length }), r.ok ? 'ok' : 'err');
  }catch(e){ $('sy-set-result').textContent = e.message; toast(e.message, 'err'); }
};
window.diffVersion = async (rel, vid) => {
  const box = $('sy-ver-diff'); if(!box) return;
  try{
    const r = await call('sync', 'diff', __syVerFolder, rel, '--from', vid, '--to', 'current');
    box.style.display = 'block';
    box.textContent = r.identical ? t('sync.diffSame') : (r.binary ? (r.note || 'binary') : (r.diff || []).join('\n'));
  }catch(e){ box.style.display = 'block'; box.textContent = e.message; }
};
/* ---- 版本历史与一键回滚 ---- */
let __syVerFolder = '';
window.closeVersions = () => { const m = $('sy-ver-dlg'); if(m) m.hidden = true; };
window.openVersions = async (id) => {
  __syVerFolder = id;
  const m = $('sy-ver-dlg'); if(m.parentNode !== document.body) document.body.appendChild(m);
  const dbox = $('sy-ver-diff'); if(dbox){ dbox.style.display='none'; dbox.textContent=''; }
  $('sy-ver-title').textContent = t('sync.versionsTitle',{id});
  $('sy-ver-hint').textContent = t('sync.versionsHint');
  m.hidden = false;
  await renderVersions();
};
window.renderVersions = async () => {
  try{
    const out = await call('sync','versions', __syVerFolder);
    const byRel = {};
    (out.versions || []).forEach(v => { (byRel[v.rel] = byRel[v.rel] || []).push(v); });
    const rels = Object.keys(byRel).sort();
    $('sy-ver-list').innerHTML = rels.length ? rels.map(rel => {
      const vs = byRel[rel];
      return `<div style="padding:8px 0;border-bottom:1px solid var(--line)"><div class="mono" style="font-weight:600;word-break:break-all">${esc(rel)}</div>${
        vs.map(v => `<div class="row" style="gap:8px;align-items:center;padding:3px 0;font-size:12px">
          <span class="badge ${v.current?'g':''}">${v.current?t('sync.verCurrent'):esc(v.by)}</span>
          <span class="dim">${esc(fmtTs(v.ts_ms))}</span><span class="dim">${fmtSize(v.size)}</span><span class="mono dim" title="${esc(v.hash)}">${esc(String(v.hash).slice(0,10))}…</span>
          <span class="spacer" style="flex:1"></span>
          <button class="sm ghost" onclick="diffVersion(decodeURIComponent('${q(rel)}'), decodeURIComponent('${q(v.id)}'))" title="${esc(t('sync.diffBtn'))}">±</button>
          <button class="sm" onclick="restoreVersion(decodeURIComponent('${q(rel)}'), decodeURIComponent('${q(v.id)}'))">${t('sync.restore')}</button>
        </div>`).join('')
      }</div>`;
    }).join('') : `<div class="empty">${t('sync.noVersions')}</div>`;
  }catch(e){ toast(e.message,'err'); }
};
window.restoreVersion = async (rel, vid) => {
  if(!confirm(t('sync.restoreConfirm',{rel}))) return;
  try{
    const r = await call('sync','restore', __syVerFolder, rel, '--version', vid);
    toast(t('sync.restored',{rel:r.restored}),'ok');
    await renderVersions(); await refreshSync();
  }catch(e){ toast(e.message,'err'); }
};

/* ================= 子模块界面生命周期 ================= */
let __sdAlive = true;
SD.on({
  show: async () => { await refreshSync(); },
  destroy: () => { __sdAlive = false; const m = $('sy-share-dlg'); if(m && m.parentNode === document.body) m.remove(); },
  event: (topic) => { if (topic.startsWith('sync/event') && state.view === 'sync') refreshSync(); },
});
setInterval(() => { if (!__sdAlive || document.hidden || state.view !== 'sync') return; refreshSync().catch(()=>{}); }, 6000);

/* ---- 右键菜单：在社交聊天等任意上下文里快速分享目录（注册到核心通用右键菜单，卸载即移除） ---- */
let __syShareCtx = null;
function sySynthSecret(){
  try{ const b = new Uint8Array(9); crypto.getRandomValues(b); return Array.from(b, x => x.toString(16).padStart(2,'0')).join(''); }catch(e){ return Math.random().toString(16).slice(2, 14); }
}
function sySynthId(){
  try{ const b = new Uint8Array(3); crypto.getRandomValues(b); return 'share-' + Array.from(b, x => x.toString(16).padStart(2,'0')).join(''); }catch(e){ return 'share-' + Math.random().toString(16).slice(2, 8); }
}
window.syncShareReroll = () => { if($('sy-sh-id')) $('sy-sh-id').value = sySynthId(); if($('sy-sh-secret')) $('sy-sh-secret').value = sySynthSecret(); };
window.closeSyncShare = () => { const m = $('sy-share-dlg'); if(m) m.hidden = true; __syShareCtx = null; };
window.openSyncShare = (ctx) => {
  __syShareCtx = ctx || {};
  const m = $('sy-share-dlg'); if(!m) return;
  const who = (ctx && ctx.nickname) ? ctx.nickname : ((ctx && ctx.nodeId) ? String(ctx.nodeId).slice(0,12) + '…' : '');
  $('sy-share-hint').textContent = who ? t('sync.shareWith',{who}) + ' · ' + t('sync.shareNoServer') : t('sync.shareNoServer');
  const paths = (state.sync.folders || []).map(f => f.path);
  $('sy-sh-paths').innerHTML = paths.map(p => `<option value="${esc(p)}"></option>`).join('');
  if(paths.length && !$('sy-sh-path').value) $('sy-sh-path').value = paths[0];
  if(!$('sy-sh-id').value.trim()) syncShareReroll();
  // 浮层挂到 body：同步子模块视图未显示时，从社交聊天右键也能看到弹窗
  if(m.parentNode !== document.body) document.body.appendChild(m);
  m.hidden = false;
  setTimeout(() => { try{ ($('sy-sh-path') || $('sy-sh-id')).focus(); }catch(e){} }, 30);
};
window.submitSyncShare = async () => {
  const path = $('sy-sh-path').value.trim(); const id = $('sy-sh-id').value.trim(); const secret = $('sy-sh-secret').value.trim();
  if(!path || !id || !secret){ toast(t('sync.shareMissing'),'err'); return; }
  if(secret.length < 6){ toast(t('sync.needAll'),'err'); return; }
  try{
    const r = await call('sync','add', path, '--id', id, '--secret', secret);
    const inv = `【星尘之网 · 工作成果同步】目录ID: ${r.id} 同步密码: ${secret}（在「工作成果同步」里添加相同目录ID+密码即可异地自动同步）`;
    try{ await navigator.clipboard.writeText(inv); }catch(e){}
    let inserted = false;
    const inp = document.getElementById('msg-text');
    if(inp){ inp.value = (inp.value ? inp.value + ' ' : '') + inv; inserted = true; try{ inp.focus(); }catch(e){} }
    toast(inserted ? t('sync.shareDone',{id:r.id}) : t('sync.shareCopied',{id:r.id}), 'ok');
    closeSyncShare();
    refreshSync().catch(()=>{});
  }catch(e){ toast(e.message,'err'); }
};
SD.core.contextMenu.register((ctx) => {
  if(!ctx) return [];
  const ok = ctx.type === 'social.message' || ctx.type === 'social.chat' || ctx.type === 'sync.folder';
  if(!ok) return [];
  return [{ id: 'sync.shareDir', icon: '📁', label: t('sync.shareMenu'), action: (c) => window.openSyncShare(c || ctx) }];
});
