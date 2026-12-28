/* ---------------- 服务转发 ---------------- */
(() => { const d = { own:[], remote:[], bridges:{} }; for (const k of Object.keys(d)) if (state.tunnel[k] === undefined) state.tunnel[k] = d[k]; })();
async function refreshTunnel(){
  try{
    const out = await call('tunnel','services');
    state.tunnel = { own: out.own || [], remote: out.remote || [], bridges: out.bridges || {} };
    $('tn-own').innerHTML = state.tunnel.own.length ? `<table><thead><tr><th>${t('tunnel.col.name')}</th><th>${t('tunnel.col.title')}</th><th>${t('tunnel.col.kind')}</th><th>${t('tunnel.col.target')}</th><th>${t('tunnel.col.state')}</th><th></th></tr></thead><tbody>${
      state.tunnel.own.map(s => `<tr><td class="mono"><b>${esc(s.name)}</b>${SD.core.fields?SD.core.fields.render('service', s.name):''}<div class="dim">txxx://${esc(s.name)}</div></td><td>${esc(s.title)}</td><td><span class="badge">${esc(s.kind)}</span></td><td class="mono">${esc(s.target)}</td>
      <td>${s.private?`<span class="badge a">${t('tunnel.privTag')}</span>`:`<span class="badge g">${t('tunnel.pubTag')}</span>`}</td>
      <td><div class="row"><button class="sm" onclick="openServiceFrom(decodeURIComponent('${q(s.name)}'), '')">${t('tunnel.openLocal')}</button><button class="sm danger" onclick="unexpose(decodeURIComponent('${q(s.name)}'))">${t('tunnel.unexposeBtn')}</button></div></td></tr>`).join('')
    }</tbody></table>` : `<div class="empty">${t('tunnel.ownEmpty')}</div>`;
    $('tn-remote').innerHTML = state.tunnel.remote.length ? `<table><thead><tr><th>${t('tunnel.col.name')}</th><th>${t('tunnel.col.title')}</th><th>${t('tunnel.col.kind')}</th><th>${t('tunnel.col.peer')}</th><th></th></tr></thead><tbody>${
      state.tunnel.remote.map(s => `<tr><td class="mono"><b>${esc(s.name)}</b>${SD.core.fields?SD.core.fields.render('service', s.name):''}</td><td>${esc(s.title)}</td><td><span class="badge">${esc(s.kind)}</span></td><td class="mono">${esc(short(s.node_id))}${SD.core.fields?SD.core.fields.render('peer', s.node_id):''}</td>
      <td><button class="sm primary" onclick="openServiceFrom(decodeURIComponent('${q(s.name)}'), '${esc(s.node_id)}')">${t('social.join')}</button></td></tr>`).join('')
    }</tbody></table>` : `<div class="empty">${t('tunnel.remoteEmpty')}</div>`;
    const bridges = Object.entries(state.tunnel.bridges);
    $('tn-bridges').innerHTML = bridges.length ? `<table><thead><tr><th>${t('tunnel.col.name')}</th><th>${t('tunnel.openUrl')}</th><th>${t('tunnel.col.kind')}</th><th></th></tr></thead><tbody>${
      bridges.map(([id, b]) => `<tr><td><b>${esc(b.service)}</b></td><td class="mono"><a href="http://${esc(b.addr)}/" target="_blank" style="color:#8fe3ee">http://${esc(b.addr)}/</a></td><td><span class="badge">${esc(b.kind||'tcp')}</span></td>
      <td><button class="sm danger" onclick="closeBridge(decodeURIComponent('${q(id)}'))">${t('tunnel.closeBtn')}</button></td></tr>`).join('')
    }</tbody></table>` : `<div class="empty">${t('tunnel.bridgesEmpty')}</div>`;
  }catch(e){ toast(e.message,'err'); }
}
window.exposeService = async () => {
  const target = $('tn-target').value.trim(); if(!target){ toast(t('tunnel.needTarget'),'err'); return; }
  const args = ['expose', target];
  const name = $('tn-name').value.trim(); if(name) args.push('--name', name);
  const title = $('tn-title').value.trim(); if(title) args.push('--title', title);
  const kind = $('tn-kind').value; if(kind) args.push('--kind', kind);
  if($('tn-private').checked) args.push('--private');
  try{
    const r = await call('tunnel','expose',...args);
    $('tn-result').innerHTML = `${t('tunnel.exposedPrefix')}<b class="mono">${esc(r.name)}</b> · <span class="mono">${esc(r.public_url)}</span> · ${t('tunnel.col.kind')} <span class="badge">${esc(r.kind)}</span> · ${r.broadcast?`<span class="badge g">${t('tunnel.pubTag')}</span>`:`<span class="badge a">${t('tunnel.privTag')}</span>`}<br>${t('tunnel.exposedSuffix',{cmd:'stardust tunnel open '+r.public_url})}`;
    toast(t('tunnel.exposedToast',{name:r.name}), 'ok');
    await refreshTunnel();
  }catch(e){ toast(e.message,'err'); }
};
window.unexpose = async (name) => { try{ await call('tunnel','unexpose', name); toast(t('tunnel.unexposed',{name}),'ok'); await refreshTunnel(); }catch(e){ toast(e.message,'err'); } };
async function doOpen(name, peer){
  const mine = state.tunnel.own.find(s => s.name === name);
  if (mine && (!peer || (state.status && peer === state.status.node_id))) {
    const url = mine.kind === 'web' ? `http://${mine.target}/` : mine.target;
    $('tn-open-result').innerHTML = `${t('tunnel.ownHint',{kind:esc(mine.kind), url:esc(url)})}<br><span class="hint">${t('tunnel.ownHint2',{cmd:`stardust tunnel open txxx://${esc(mine.name)} --peer &lt;ID&gt;`})}</span>`;
    toast(t('tunnel.ownToast',{url}), 'ok');
    return;
  }
  const args = ['open', name];
  if(peer) args.push('--peer', peer);
  const listen = $('tn-open-listen').value.trim(); if(listen) args.push('--listen', listen);
  const r = await call('tunnel','open',...args);
  const url = r.local_url || ('http://' + r.listen + '/');
  $('tn-open-result').innerHTML = `${t('tunnel.openTitle',{service:esc(r.service), peer:esc(short(r.peer))})}<br>${t('tunnel.openUrl')}<a href="${esc(url)}" target="_blank" style="color:#8fe3ee">${esc(url)}</a>${r.opened_in_browser?t('tunnel.openOpened'):''}<br><span class="hint">${t('tunnel.openHint')}</span>`;
  toast(t('tunnel.bridgeReady',{url}), 'ok');
  await refreshTunnel();
}
window.openService = async () => {
  const name = $('tn-open-name').value.trim(); if(!name){ toast(t('tunnel.needService'),'err'); return; }
  try{ await doOpen(name.replace(/^txxx:\/\//i,''), $('tn-open-peer').value.trim()); }catch(e){ toast(e.message,'err'); }
};
window.openServiceFrom = async (name, peer) => { try{ await doOpen(name, peer); }catch(e){ toast(e.message,'err'); } };
window.closeBridge = async (id) => { try{ await call('tunnel','close', id); toast(t('tunnel.bridgeClosed'),'ok'); await refreshTunnel(); }catch(e){ toast(e.message,'err'); } };

/* ================= 子模块界面生命周期 ================= */
let __sdAlive = true;
SD.on({
  show: async () => { await refreshTunnel(); },
  destroy: () => { __sdAlive = false; },
  event: (topic) => { if (topic.startsWith('tunnel/') && state.view === 'tunnel') refreshTunnel(); },
});
setInterval(() => { if (!__sdAlive || document.hidden || state.view !== 'tunnel') return; refreshTunnel().catch(()=>{}); }, 6000);

if(SD.core && SD.core.fields && SD.core.fields.register){
  SD.core.fields.register('service', {
    icon: '⧉', label: '', hint: '复制服务名（如 svc.123456），对端可在 tunnel open 或控制台中粘贴访问。',
    copied: '服务名已复制',
  });
}
