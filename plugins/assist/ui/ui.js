/* ---------------- 远程协助（assist）子模块界面 ---------------- */
(() => { const d = { sessions: [], nodeId: '' }; for (const k of Object.keys(d)) if (state.assist[k] === undefined) state.assist[k] = d[k]; })();
let __asIncomingSid = '';
function asStatusText(s){ return t('assist.st' + String(s || '').replace(/^./, c => c.toUpperCase())); }
function asRoleText(s){ return s.role === 'host' ? t('assist.roleHost') : t('assist.roleViewer'); }
function asWho(s){
  if(s.role === 'viewer') return s.peer_nick || (s.peer ? String(s.peer).slice(0, 12) + '…' : '?');
  return s.peer_nick || (s.peer ? String(s.peer).slice(0, 12) + '…' : '?');
}
async function refreshAssist(){
  try{
    const out = await call('assist','sessions');
    state.assist.sessions = out.sessions || [];
    state.assist.nodeId = out.node_id || state.assist.nodeId || '';
    renderAssist();
  }catch(e){ toast(e.message, 'err'); }
}
window.refreshAssist = refreshAssist;
// 复制按钮用 encodeURIComponent 传入，避免引号/换行破坏内联 onclick；真正复制时必须解码回原文
window.assistCopy = (enc, msgEnc) => copyText(decodeURIComponent(enc || ''), decodeURIComponent(msgEnc || ''));
function renderAssistMobile(list){
  const box = $('as-mobile-box'); if(!box) return;
  const m = (list || []).find(s => s.kind === 'mobile' && (s.status === 'active' || s.status === 'pending'));
  if(!m){ box.innerHTML = ''; return; }
  box.innerHTML = `<div class="as-mobile-info">
    ${m.public_url ? `<div><b>${esc(t('assist.mobilePublicUrl'))}：</b><span class="as-url">${esc(m.public_url)}</span> <button class="sm ghost" onclick="assistCopy('${q(m.public_url||'')}', '${q(t('assist.copied'))}')">${esc(t('assist.copy'))}</button></div>` : ''}
    <div><b>${esc(t('assist.mobileUrl'))}：</b><span class="as-url">${esc(m.mobile_url||'')}</span> <button class="sm ghost" onclick="assistCopy('${q(m.mobile_url||'')}', '${q(t('assist.copied'))}')">${esc(t('assist.copy'))}</button></div>
    <div><b>${esc(t('assist.mobileCode'))}：</b><span class="as-code">${esc(m.mobile_code||'')}</span> <button class="sm ghost" onclick="assistCopy('${q(m.mobile_code||'')}', '${q(t('assist.copied'))}')">${esc(t('assist.copy'))}</button>
      <button class="sm danger" style="margin-left:6px" onclick="assistEnd(decodeURIComponent('${q(m.sid)}'))">${esc(t('assist.mobileStop'))}</button></div>
    <div class="hint">${esc(t('assist.mobileOpenHint'))}</div>
    ${(m.pending && m.pending.length) ? `<div class="as-pending" style="margin-top:10px;padding:10px;border:1px solid #f59e0b;border-radius:8px">
      <div><b>${esc(t('assist.mobilePendingTitle'))}</b></div>
      <div class="hint">${esc(t('assist.mobilePendingHint'))}</div>
      ${m.pending.map(p => `<div class="row" style="gap:6px;align-items:center;margin-top:6px">
        <span style="flex:1">${esc(t('assist.mobilePendingItem', {name: p.name || '?', peer: p.peer || '?'}))}</span>
        <button class="sm primary" onclick="assistMobileApprove(decodeURIComponent('${q(m.sid)}'), decodeURIComponent('${q(p.peer||'')}'), true)">${esc(t('assist.mobileApprove'))}</button>
        <button class="sm danger" onclick="assistMobileApprove(decodeURIComponent('${q(m.sid)}'), decodeURIComponent('${q(p.peer||'')}'), false)">${esc(t('assist.mobileDeny'))}</button>
      </div>`).join('')}
    </div>` : ''}
  </div>`;
}
window.assistMobileApprove = async (sid, peer, allow) => {
  try{
    await call('assist', allow ? 'mobile-approve' : 'mobile-deny', sid, peer);
    toast(allow ? t('assist.mobileApproved') : t('assist.mobileDenied'), 'ok');
    await refreshAssist();
  }catch(e){ toast(e.message, 'err'); }
};
window.assistMobileStart = async (publicMode) => {
  const el = $('as-mobile-code');
  const code = el ? el.value.trim() : '';
  const vo = $('as-mobile-viewonly');
  try{
    const args = ['mobile']; if(code) args.push('--code', code);
    if(vo && vo.checked) args.push('--view-only');
    if(publicMode) args.push('--public', 'https://sdn.51pwn.com');
    const r = await call('assist', ...args);
    if(el) el.value = '';
    toast(publicMode ? t('assist.mobilePublicStarted') : t('assist.mobileStarted'), 'ok');
    await refreshAssist();
    return r;
  }catch(e){ toast(e.message, 'err'); }
};
function renderAssist(){
  const box = $('as-sessions'); if(!box) return;
  const list = state.assist.sessions || [];
  $('as-summary').textContent = list.length ? t('assist.sessions') + ' · ' + list.length : '';
  renderAssistMobile(list);
  if(!list.length){ box.innerHTML = `<div class="empty">${esc(t('assist.empty'))}</div>`; return; }
  box.innerHTML = `<table><thead><tr><th>${esc(t('assist.sessions'))}</th><th>${esc(t('assist.peer'))}</th><th>${esc(t('assist.note'))}</th><th>${esc(t('assist.sessions'))}</th><th></th></tr></thead><tbody>${
    list.map(s => {
      const acts = [];
      if(s.role === 'viewer' && s.status === 'pending'){
        acts.push(`<button class="sm primary" onclick="assistAccept(decodeURIComponent('${q(s.sid)}'))">${esc(t('assist.acceptOpen'))}</button>`);
        acts.push(`<button class="sm danger" onclick="assistDecline(decodeURIComponent('${q(s.sid)}'))">${esc(t('assist.decline'))}</button>`);
      }
      if(s.status === 'active' && s.role === 'viewer' && s.local_url){
        acts.push(`<button class="sm primary" onclick="assistOpenUrl(decodeURIComponent('${q(s.local_url)}'))">${esc(t('assist.open'))}</button>`);
      }
      if(s.status === 'pending' || s.status === 'active'){
        acts.push(`<button class="sm ghost" onclick="assistEnd(decodeURIComponent('${q(s.sid)}'))">${esc(t('assist.end'))}</button>`);
      }
      return `<tr>
        <td><b>${esc(s.sid)}</b>${SD.core.fields?SD.core.fields.render('session', s.sid):''}<div class="sm muted">${esc(asRoleText(s))} · ${fmtTs(s.created_ms)}</div></td>
        <td><div class="mono sm">${esc(asWho(s))}</div><div class="mono sm dim">${esc(String(s.peer||'').slice(0,16))}…</div>${s.peer&&SD.core.fields?SD.core.fields.render('peer', s.peer):''}</td>
        <td class="sm">${esc(s.note || '')}</td>
        <td><span class="as-badge ${esc(s.status)}">${esc(asStatusText(s.status))}</span>${s.role==='viewer' && s.local_url ? `<div class="as-url">${esc(s.local_url)}</div>` : ''}</td>
        <td><div class="as-session-actions">${acts.join('')}</div></td>
      </tr>`;
    }).join('')
  }</tbody></table>`;
}
function assistOpenUrl(url){
  if(!url) return;
  const w = window.open('about:blank', '_blank');
  if(w){ try{ w.opener = null; }catch(e){} try{ w.location.href = url; }catch(e){} }
  else toast(t('assist.opened', {url}), 'ok');
}
window.assistOpenUrl = assistOpenUrl;
window.assistOpenInvite = (ctx) => {
  ctx = ctx || {};
  if(ctx.nodeId) $('as-dlg-peer').value = ctx.nodeId;
  $('as-dlg-note').value = '';
  const who = ctx.nickname || '';
  $('as-dlg-who').textContent = who ? t('assist.dlgWho', {who}) : t('assist.dlgAny');
  const m = $('as-invite-dlg');
  // 插件区域在自己的视图未显示时是 display:none，浮层需挂到 body（portal）才能从聊天等任意视图弹出
  if(m && m.parentNode !== document.body) document.body.appendChild(m);
  if(m) m.hidden = false;
  setTimeout(() => { try{ ($('as-dlg-note') || $('as-dlg-peer')).focus(); }catch(e){} }, 30);
};
window.assistCloseInvite = () => { const m = $('as-invite-dlg'); if(m) m.hidden = true; };
window.assistSubmitInvite = async (fromDlg) => {
  const peerEl = fromDlg ? $('as-dlg-peer') : $('as-peer');
  const noteEl = fromDlg ? $('as-dlg-note') : $('as-note');
  const peer = peerEl ? peerEl.value.trim() : '';
  const note = noteEl ? noteEl.value.trim() : '';
  if(!peer){ toast(t('assist.needPeer'), 'err'); return; }
  if(state.assist.nodeId && peer === state.assist.nodeId){ toast(t('assist.selfPeer'), 'err'); return; }
  const nick = (state.social && state.social.profile && state.social.profile.nickname) || '';
  try{
    const args = ['invite', peer]; if(note) args.push('--note', note); if(nick) args.push('--nick', nick);
    const r = await call('assist', ...args);
    toast(t('assist.inviteSent'), 'ok');
    window.assistCloseInvite();
    if(peerEl && !fromDlg) peerEl.value = '';
    await refreshAssist();
    return r;
  }catch(e){ toast(e.message, 'err'); }
};
window.assistAccept = async (sid) => {
  // 用户点击时同步开空白窗口，避免 await 之后被弹窗拦截
  const w = window.open('about:blank', '_blank');
  if(w){ try{ w.opener = null; }catch(e){} }
  try{
    const r = await call('assist','accept', sid);
    const url = r && r.local_url;
    if(url && w){ try{ w.location.href = url; }catch(e){} }
    else if(url) toast(t('assist.opened', {url}), 'ok');
    if(!url && w){ try{ w.close(); }catch(e){} }
    await refreshAssist();
  }catch(e){
    if(w){ try{ w.close(); }catch(err){} }
    toast(t('assist.acceptFail') + ': ' + e.message, 'err');
  }
};
window.assistDecline = async (sid) => { try{ await call('assist','decline', sid); await refreshAssist(); }catch(e){ toast(e.message, 'err'); } };
window.assistEnd = async (sid) => { try{ await call('assist','end', sid); toast(t('assist.ended', {sid}), 'ok'); await refreshAssist(); }catch(e){ toast(e.message, 'err'); } };
function assistShowIncoming(P){
  __asIncomingSid = P.sid || '';
  const who = P.nickname || (P.from ? String(P.from).slice(0, 12) + '…' : '?');
  const note = P.note ? ' · ' + P.note : '';
  $('as-incoming-info').textContent = t('assist.incomingInfo', {who, note});
  const m = $('as-incoming-dlg');
  if(m && m.parentNode !== document.body) document.body.appendChild(m);
  if(m) m.hidden = false;
}
function assistHideIncoming(){ const m = $('as-incoming-dlg'); if(m) m.hidden = true; __asIncomingSid = ''; }
window.assistHideIncoming = assistHideIncoming;
window.assistIncomingAccept = async () => { const sid = __asIncomingSid; assistHideIncoming(); if(sid) await window.assistAccept(sid); };
window.assistIncomingDecline = async () => { const sid = __asIncomingSid; assistHideIncoming(); if(sid) await window.assistDecline(sid); };

/* ================= 生命周期与事件 ================= */
let __sdAlive = true;
SD.on({
  show: async () => { await refreshAssist(); },
  hide: () => { assistHideIncoming(); window.assistCloseInvite(); },
  destroy: () => { __sdAlive = false; assistHideIncoming(); window.assistCloseInvite(); for(const id of ['as-invite-dlg','as-incoming-dlg']){ const m = $(id); if(m && m.parentNode === document.body) m.remove(); } },
  lang: () => { if(state.assist && state.assist.sessions) renderAssist(); },
  event: (topic, P) => {
    if(topic.startsWith('assist/invite')){
      const who = (P && (P.nickname || (P.from ? String(P.from).slice(0,12) + '…' : ''))) || '';
      toast(t('assist.incomingToast', {who}), 'ok');
      assistShowIncoming(P || {});
      refreshAssist().catch(()=>{});
    } else if(topic.startsWith('assist/sessions')){
      refreshAssist().catch(()=>{});
    } else if(topic.startsWith('assist/active')){
      toast(t('assist.stActive') + ' · ' + (P.sid || ''), 'ok');
      refreshAssist().catch(()=>{});
    }
  },
});
setInterval(() => { if(!__sdAlive || document.hidden || state.view !== 'assist') return; refreshAssist().catch(()=>{}); }, 5000);

/* 注册到核心通用右键菜单：默认任何位置都可发起远程协助；在聊天消息/头像上右键自动带入对方节点 ID */
SD.core.contextMenu.register((ctx) => {
  ctx = ctx || {};
  const who = ctx.nickname || '';
  const label = who ? t('assist.menuTo', {who}) : t('assist.menu');
  return [{ id: 'assist.invite', icon: '🤝', label, action: (c) => window.assistOpenInvite(c || ctx) }];
});
/* 字段扩展：节点 ID / 节点票据默认隐藏，由本子模块提供点击复制与悬停使用说明（其它子模块也可对同字段追加自己的扩展） */
if(SD.core && SD.core.fields && SD.core.fields.register){
  SD.core.fields.register('node_id', {
    icon: '⧉', label: '',
    hint: '复制本机节点 ID（远程协助邀请/会话排查时使用）。提示：通常直接复制节点票据更可靠；添加对等节点、发起协助时粘贴到对应输入框。',
    copied: '节点 ID 已复制',
  });
  SD.core.fields.register('peer', {
    icon: '⧉', label: '', hint: '复制该对等节点 ID。远程协助、添加对等节点或会话排查时可直接粘贴；跨公网/无 relay 场景请优先复制完整节点票据。',
    copied: '节点 ID 已复制',
  });
  SD.core.fields.register('session', {
    icon: '⧉', label: '', hint: '复制远程协助会话 ID（用于在双方日志或会话列表中对账/排查）。',
    copied: '会话 ID 已复制',
  });
  SD.core.fields.register('node_ticket', {
    icon: '⧉', label: '',
    hint: '复制本机节点票据（endpoint 地址，含节点 ID 与直连/打洞地址）。发给对方后，对方在「仪表盘 → 添加对等节点」粘贴；或在自己发起远程协助时作为引导票据使用。',
    copied: '节点票据已复制',
  });
}
