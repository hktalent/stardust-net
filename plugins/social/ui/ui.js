/* ---------------- 社交 ---------------- */
/* 私有状态默认值：主程序壳只创建空对象 state.social，这里补齐字段 */
(() => { const d = { channels:[], discovered:[], sel:null, messages:[], profile:null, pending:[], ttl:60, clockSkew:0, autoToken:'' };
  for (const k of Object.keys(d)) if (state.social[k] === undefined) state.social[k] = d[k]; })();
/* ---- 浏览器会话 id：同一节点被多个浏览器共用（Demo 单实例多用户）时区分"本浏览器发出的"和"其他浏览器发出的" ---- */
function sdClient(){
  try{
    let v = localStorage.getItem('sd_social_client');
    if(!v){ v = (window.sdHex ? sdHex(16) : (Date.now().toString(16) + Math.random().toString(16).slice(2))).slice(0,32); localStorage.setItem('sd_social_client', v); }
    return v;
  }catch(e){
    if(!window.__sdClient) window.__sdClient = 'tab' + Math.random().toString(16).slice(2, 18);
    return window.__sdClient;
  }
}
/* 一条消息是否应当显示为"自己发出"（靠右）：服务端 mine=true 且 client_id 为空（旧数据/其他节点）或等于本浏览器会话 */
function sdMsgMine(m){
  if(!m || !m.mine) return false;
  return !m.client_id || m.client_id === sdClient();
}
/* ---- 浮动图层：个人资料 / 发现规则 / 频道 / 发现公开频道（不默认展开，点左侧图标弹出） ---- */
window.openSdDialog = (name) => {
  document.querySelectorAll('.sd-modal').forEach(m => m.hidden = true);
  const m = $('dlg-' + name); if (!m) return;
  if (name === 'channels') randomChatDefaults(false);      // 打开即带随机默认值，回车即可开启聊天
  m.hidden = false;
  if (name === 'discover') discoverChannels(true);
  setTimeout(() => {
    const el = name === 'channels' ? $('new-ch-name') : name === 'rules' ? $('pf-rule') : name === 'profile' ? $('pf-nick') : m.querySelector('button');
    try{ if (el) el.focus(); }catch(e){}
  }, 30);
};
window.closeSdDialog = (name) => { const m = $('dlg-' + name); if (m) m.hidden = true; };
window.closeAllSdDialogs = () => document.querySelectorAll('.sd-modal').forEach(m => m.hidden = true);

/* ---- 提示音：同频道有人在线播放 online.mp3；有新消息到达播放 msg.mp3（audio 元素内嵌在 ui.html） ---- */
function sdSoundEnabled(){ try{ return localStorage.getItem('sd_social_sound') !== '0'; }catch(e){ return true; } }
function sdSyncSoundToggle(){
  const on = sdSoundEnabled();
  const el = $('snd-on'); if(el) el.checked = on;
  const b = $('snd-btn'); if(b){ b.textContent = on ? '🔊' : '🔇'; b.classList.toggle('snd-off', !on); }
}
let __sdPendingSound = null;
function sdPlaySound(kind){
  if(!sdSoundEnabled()) return;
  const el = $(kind === 'online' ? 'snd-online' : 'snd-msg');
  if(!el) return;
  try{
    el.currentTime = 0;
    const p = el.play();
    if(p && p.catch) p.catch(() => { __sdPendingSound = kind; });   // 浏览器自动播放策略拦截：等首次交互补播
  }catch(e){ __sdPendingSound = kind; }
}
function sdFlushPendingSound(){
  const k = __sdPendingSound; if(!k) return;
  __sdPendingSound = null;
  sdPlaySound(k);
}
document.addEventListener('pointerdown', sdFlushPendingSound, true);
document.addEventListener('keydown', sdFlushPendingSound, true);
window.toggleSound = () => {
  try{ localStorage.setItem('sd_social_sound', ($('snd-on') && $('snd-on').checked) ? '1' : '0'); }catch(e){}
  if(sdSoundEnabled()) sdPlaySound('online');   // 打开开关时即试听，同时解锁浏览器音频
  sdSyncSoundToggle();
};
window.toggleSoundBtn = () => {
  const el = $('snd-on'); if(!el) return;
  el.checked = !sdSoundEnabled();
  toggleSound();
};
/* ---- 自动删除设置浮层：固定定位到视口坐标，避免被 .chat 的 overflow:hidden 裁切/遮挡 ---- */
function sdPlaceTtlPop(){
  const w = $('ttl-wrap'), p = $('ttl-pop'); if(!w || !p) return;
  const r = w.getBoundingClientRect();
  const pw = Math.min(310, window.innerWidth - 16);
  p.style.width = pw + 'px';
  let left = Math.min(r.left, window.innerWidth - pw - 8);
  left = Math.max(8, left);
  p.style.left = left + 'px';
  p.style.top = '0px';
  const ph = p.offsetHeight || 160;
  let top = r.bottom + 4;
  if (top + ph > window.innerHeight - 8) top = Math.max(8, r.top - ph - 4);
  p.style.top = top + 'px';
}
/* ---- 自动刷新倒计时时钟：环形进度 + 秒数，随 4 秒轮询同步走完一圈 ---- */
const SD_REFRESH_MS = 4000;
let __sdNextRefresh = Date.now() + SD_REFRESH_MS;
function sdUpdateRefreshCountdown(){
  const el = $('ar-num'), prog = $('ar-prog'), wrap = $('auto-refresh');
  if(!el && !prog) return;
  const left = Math.max(0, __sdNextRefresh - Date.now());
  const secs = Math.max(0, Math.ceil(left / 1000));
  if(el) el.textContent = String(secs);
  if(prog){
    const ratio = Math.max(0, Math.min(1, left / SD_REFRESH_MS));
    prog.style.strokeDashoffset = String(56.55 * (1 - ratio));
  }
  if(wrap){
    const base = t('social.autoRefreshTip');
    wrap.title = secs > 0 ? `${base} · ${secs}s` : base;
  }
}
function sdOtherOnline(chName){
  const c = (state.social.channels || []).find(x => x.name === chName);
  return c ? (c.members || []).filter(m => !m.self).map(m => m.node_id || m.nickname).sort() : [];
}
/* 当前打开的频道里出现其他在线成员（首次发现或新成员上线）时播放一次 online.mp3；轮询未变化不重复播放 */
function sdCheckOnlineSound(){
  const sel = state.social.sel; if(!sel) return;
  if(!state.social._onlineSeen) state.social._onlineSeen = {};
  const key = sdOtherOnline(sel).join(',');
  const prev = state.social._onlineSeen[sel];
  state.social._onlineSeen[sel] = key;
  if(key && key !== prev) sdPlaySound('online');
}
async function loadSocial(){
  const info = await call('social','whoami');
  state.social.profile = info.profile;
  const ttl = info.profile.auto_delete_secs == null ? 60 : Number(info.profile.auto_delete_secs);
  state.social.ttl = ttl;
  $('ttl-on').checked = ttl > 0;
  $('ttl-secs').value = ttl > 0 ? ttl : 60;
  $('ttl-secs').disabled = !(ttl > 0);
  $('ttl-label').title = t('social.ttlTip');
  sdSyncTtlBadge(ttl);
  sdSyncSoundToggle();
  $('pf-nick').value = info.profile.nickname || '';
  $('pf-gender').value = info.profile.gender || 'n';
  $('pf-avatar').value = info.profile.avatar || '';
  $('pf-dl').value = info.profile.download_dir || '';
  const rules = info.profile.discover_rules || [];
  $('rule-hint').textContent = rules.length ? t('social.rulesCur') + rules.join(', ') : t('social.rulesNone');
  if(rules.length) $('pf-rule').value = rules.join(',');
  await loadChannels();
  if(state.social.sel) await loadMessages(); else renderMessages();
}
window.saveProfile = async () => {
  const args = ['set','--nick',$('pf-nick').value.trim(),'--gender',$('pf-gender').value];
  const av = $('pf-avatar').value.trim(); if(av) args.push('--avatar', av);
  args.push('--download-dir', $('pf-dl').value.trim());
  try{ await call('social','profile',...args); toast(t('social.profileSaved'),'ok'); await loadSocial(); closeSdDialog('profile'); }catch(e){ toast(e.message,'err'); }
};
function sdSyncTtlBadge(ttl){
  const b = $('ttl-badge'); const w = $('ttl-wrap');
  if(b) b.textContent = ttl > 0 ? (ttl >= 3600 && ttl % 3600 === 0 ? (ttl/3600) + 'h' : ttl + 's') : 'off';
  if(w) w.classList.toggle('ttl-off', !(ttl > 0));
}
window.applyTtlSetting = async () => {
  const on = $('ttl-on').checked;
  $('ttl-secs').disabled = !on;
  let secs = on ? Math.floor(Number($('ttl-secs').value)) : 0;
  if (on && !(secs >= 1 && secs <= 86400)) { secs = 60; $('ttl-secs').value = 60; }
  try{
    await call('social','profile','set','--auto-delete', String(secs));
    state.social.ttl = secs;
    sdSyncTtlBadge(secs);
    toast(on ? t('social.ttlOn',{s:secs}) : t('social.ttlOff'), 'ok');
    if(state.social.sel) await loadMessages(); else renderMessages();
  }catch(e){ toast(e.message,'err'); }
};
window.clearMessages = async () => {
  if(!confirm(t('social.clearTitle'))) return;
  const sel = state.social.sel;
  try{
    const r = sel ? await call('social','clear', sel) : await call('social','clear','--all');
    toast(t('social.cleared',{n:r.cleared||0}), 'ok');
    state.social.messages = [];
    renderMessages();
    if(sel) await loadMessages();
  }catch(e){ toast(e.message,'err'); }
};
window.setRule = async (clear) => {
  try{
    if(clear) await call('social','profile','set','--clear-rules');
    else {
      const rules = $('pf-rule').value.split(',').map(s=>s.trim()).filter(Boolean);
      await call('social','profile','set','--clear-rules');
      for(const r of rules) await call('social','profile','set','--rule', r);
    }
    toast(clear?t('social.rulesCleared'):t('social.rulesSaved'),'ok'); await loadSocial();
  }catch(e){ toast(e.message,'err'); }
};
async function loadChannels(){
  const out = await call('social','channels');
  const prev = state.social.channels || [];
  state.social.channels = out.channels || [];
  const prevNames = new Set(prev.map(c => c.name));
  const added = state.social.channels.filter(c => !prevNames.has(c.name)).map(c => c.name);
  // 之前已有列表（非首次加载）时发现新频道：提示一下，说明异步同步到了
  if(prev.length && added.length) toast(t('social.channelSynced',{names: added.join(', ')}), 'ok');
  // 没有选中频道时自动打开第一个同步到的频道，另一浏览器创建后这边无需手动点击
  if(!state.social.sel && state.social.channels.length) state.social.sel = state.social.channels[0].name;
  renderChannels();
  renderChatHead();
  sdCheckOnlineSound();
}
function renderChannels(){
  const chs = state.social.channels;
  $('ch-count').textContent = chs.length ? t('social.joinedN',{n:chs.length}) : '';
  const bd = $('ch-badge'); if (bd) { bd.textContent = chs.length ? String(chs.length) : ''; bd.classList.toggle('hidden', !chs.length); }
  $('channel-list').innerHTML = chs.length ? chs.map(c => {
    const sel = state.social.sel === c.name ? 'sel' : '';
    const badges = (c.public ? `<span class="badge v">${t('social.public')}</span>` : `<span class="badge a">${t('social.anon')}</span>`) + (c.creator ? `<span class="badge">${t('social.mine')}</span>` : '')
      + (c.approval ? `<span class="badge">${t('social.entApprovalShort')}</span>` : '') + (c.readonly ? `<span class="badge">${t('social.entReadonlyShort')}</span>` : '')
      + (c.pending_join ? `<span class="badge a">${t('social.entPendingShort')}</span>` : '')
      + (c.pending_requests ? `<span class="badge" style="background:#c2410c;color:#fff">${t('social.entRequestsBadge',{n:c.pending_requests})}</span>` : '');
    const others = (c.members||[]).filter(m=>!m.self).map(m=>m.nickname);
    return `<div class="item ${sel}" onclick="selectChannel(decodeURIComponent('${q(c.name)}'))">
      <div style="flex:1;min-width:0"><div class="row" style="gap:6px"><b>${esc(c.name)}</b>${window.SD&&SD.core&&SD.core.fields?SD.core.fields.render('channel', c.name):''}${badges}</div>
      <div class="sm muted" style="margin-top:2px">${esc(t('social.onlineN',{n: c.members_online||0, names: others.join(', ') || t('social.noOther')}))}</div></div>
    </div>`;
  }).join('') : `<div class="empty">${t('social.noChannels')}</div>`;
  renderChatHead();
}
window.selectChannel = async (name) => { state.social.sel = name; if(state.social._onlineSeen) delete state.social._onlineSeen[name]; closeSdDialog('channels'); closeSdDialog('discover'); await loadChannels(); await loadMessages(); setTimeout(() => { const el = $('msg-text'); if (el) try{ el.focus(); }catch(e){} }, 30); };
async function loadMessages(){
  const sel = state.social.sel;
  if(!sel){ renderMessages(); return; }
  try{
    const out = await call('social','recv', sel, '--limit','100');
    const ttl = (out.auto_delete_secs != null) ? Number(out.auto_delete_secs) : (state.social.ttl || 0);
    state.social.ttl = ttl;
    if(out.now_ms) state.social.clockSkew = Number(out.now_ms) - Date.now();
    // 本地二次过滤：到期消息即刻消失，绝不停留在「删除中…」占位
    const now = Date.now() + (state.social.clockSkew || 0);
    const seen = new Set();
    state.social.messages = (out.messages || []).filter(m => {
      if(ttl > 0){
        const exp = (m.received_ms || m.ts_ms || 0) + ttl * 1000;
        if(!(exp > now)) return false;
      }
      // 本地去重（同一发送者 + 时间戳 + 文本 + 附件哈希只渲染一条），兜底旧数据/异常重传
      const key = [m.from || '', m.ts_ms || 0, m.text || '', (m.attachments||[]).map(a => a.hash || a.name || '').join(',')].join('|');
      if(seen.has(key)) return false;
      seen.add(key);
      return true;
    });
    renderMessages();
  }catch(e){
    if(String(e.message).includes('未加入频道') || /not.*join/i.test(String(e.message))){ state.social.sel = null; toast(t('social.channelGone'),'err'); await loadChannels(); }
    else toast(e.message,'err');
  }
}
window.loadMessages = loadMessages;
/** 通过本机控制台的 /api/blob 流式读取（支持 Range）读取 blob 存储里的附件内容。 */
function blobUrl(a){
  return '/api/blob?hash=' + encodeURIComponent(a.hash || '') + '&name=' + encodeURIComponent(a.name || '') + '&token=' + encodeURIComponent(TOKEN);
}
/** 把纯文本里的 http(s) 链接变成可点击、在新窗口打开的 <a>（先转义 HTML 再匹配，杜绝 XSS）。 */
function linkify(text){
  return esc(text).replace(/https?:\/\/[^\s<>"']+/g, m => {
    let trail = '';
    while(/[),.;:!?，。；：！？)）】》」』]$/.test(m)){ trail = m.slice(-1) + trail; m = m.slice(0, -1); }
    if(!m) return trail;
    return `<a class="msg-link" href="${m}" target="_blank" rel="noopener noreferrer">${m}</a>` + trail;
  });
}
function attHtml(a, mine){
  const nm = esc(a.name || '');
  const url = (a.hash && a.hash.length === 64) ? blobUrl(a) : '';
  // 图片 / 视频 / 语音（音频）：下载完成（收到文件已落盘）后直接内联渲染并可播放
  const ready = !!url && (mine || !!a.path);
  const cap = `<div class="att-cap"><b>${nm}</b> <span class="dim">${fmtSize(a.size)}</span></div>`;
  // 只有栅格图片才内联 <img>（SVG 不在服务端内联白名单里，按普通附件下载，避免同源脚本注入）
  if(a.kind === 'image' && ready && /^.*\.(png|jpe?g|gif|webp|bmp|avif|ico)$/i.test(a.name || '')){
    return `<div class="att att-media-wrap"><a class="att-img-link" href="${url}" target="_blank" rel="noopener noreferrer" title="${nm}"><img class="att-img" src="${url}" alt="${nm}" loading="lazy"></a>${cap}</div>`;
  }
  if(a.kind === 'video' && ready){
    return `<div class="att att-media-wrap"><video class="att-video" controls preload="metadata" playsinline src="${url}"></video>${cap}</div>`;
  }
  if(a.kind === 'audio' && ready){
    return `<div class="att att-media-wrap"><div class="att-audio-row"><span>🎤</span><audio class="att-audio" controls preload="metadata" src="${url}"></audio></div>${cap}</div>`;
  }
  if((a.kind === 'image' || a.kind === 'video' || a.kind === 'audio') && !ready && a.hash){
    const ico = a.kind === 'image' ? '🖼' : a.kind === 'video' ? '🎞' : '🎤';
    return `<div class="att"><span>${ico}</span><div style="min-width:0"><div><b>${nm}</b> <span class="dim">${fmtSize(a.size)} · ${t('social.receiving')}</span></div><div class="mono">${esc(a.path||'…')}</div></div></div>`;
  }
  const ico = a.kind === 'video' ? '🎞' : a.kind === 'audio' ? '🎤' : a.kind === 'image' ? '🖼' : '📎';
  const title = url ? `<a class="msg-link" href="${url}" target="_blank" rel="noopener noreferrer" download="${nm}"><b>${nm}</b></a>` : `<b>${nm}</b>`;
  return `<div class="att"><span>${ico}</span><div style="min-width:0"><div>${title} <span class="dim">${fmtSize(a.size)}</span></div><div class="mono">${esc(a.path||'…')}</div></div></div>`;
}
/** 气泡头像：取昵称首字符 + 由节点/昵称决定的稳定渐变色；自己固定紫色，别人按哈希取色。 */
function avatarHtml(m){
  const nick = String(m.nickname || '').trim();
  const ch = (Array.from(nick)[0] || '?').toUpperCase();
  let hue = 265;
  if(!sdMsgMine(m)){
    const key = String(m.from || nick || '?');
    let h = 0; for(let i=0;i<key.length;i++) h = (h * 31 + key.charCodeAt(i)) >>> 0;
    hue = h % 360;
  }
  const mine = sdMsgMine(m);
  const style = mine ? '' : `background:linear-gradient(135deg,hsl(${hue} 55% 46%),hsl(${(hue+28)%360} 55% 36%))`;
  return `<div class="msg-avatar${mine?' mine':''}" title="${esc(nick)}" style="${style}">${esc(ch)}</div>`;
}
function renderMessages(){
  const box = $('msgs'); if(!box) return;
  if(!state.social.sel){ box.innerHTML = `<div class="empty">${t('social.chat.pick')}</div>`; return; }
  const seen = new Set();
  const msgs = (state.social.messages || []).filter(m => {
    const key = [m.from || '', m.ts_ms || 0, m.text || '', (m.attachments||[]).map(a => a.hash || a.name || '').join(',')].join('|');
    if(seen.has(key)) return false;
    seen.add(key);
    return true;
  });
  const ttl = state.social.ttl || 0;
  box.innerHTML = msgs.length ? msgs.map(m => {
    const exp = ttl > 0 ? ((m.received_ms || m.ts_ms) + ttl * 1000) : 0;
    // 微信式气泡布局：自己发出的靠右（头像在右），别人发来的靠左（头像在左）
    const mine = sdMsgMine(m);
    const av = avatarHtml(m);
    return `<div class="msg-row ${mine?'mine':'other'}" data-ctx="social.message" data-node-id="${esc(m.from||'')}" data-nickname="${esc(m.nickname||'')}" data-channel="${esc(state.social.sel||'')}">
      ${av}
      <div class="msg ${mine?'mine':'other'}">
        <div class="meta"><span class="nick">${esc(m.nickname||'')}</span><span>${fmtTs(m.ts_ms)}</span>${exp?`<span class="ttl" data-exp="${exp}" data-ttl="${ttl}" title="${esc(t('social.msgTtlTip',{s:ttl}))}"><svg class="ttl-ring" viewBox="0 0 24 24" aria-hidden="true"><circle class="ttl-track" cx="12" cy="12" r="9"></circle><circle class="ttl-prog" cx="12" cy="12" r="9"></circle></svg><span class="ttl-num"></span></span>`:''}</div>
        ${m.text?`<div class="txt">${linkify(m.text)}</div>`:''}
        ${(m.attachments||[]).map(a => attHtml(a, mine)).join('')}
      </div>
    </div>`;
  }).join('') : `<div class="empty">${t('social.chat.empty')}</div>`;
  box.scrollTop = box.scrollHeight;
  tickCountdowns();
}
/** 每秒刷新每条消息的剩余倒计时；到期后向守护进程重新拉取（服务端 tick 负责真正删除）。 */
function tickCountdowns(){
  const els = document.querySelectorAll('#msgs [data-exp]');
  if(!els.length) return;
  const now = Date.now() + (state.social.clockSkew || 0);
  let expired = false;
  els.forEach(el => {
    const left = Math.ceil((Number(el.dataset.exp) - now) / 1000);
    const ttlS = Math.max(1, Number(el.dataset.ttl) || 60);
    const num = el.querySelector('.ttl-num'), prog = el.querySelector('.ttl-prog');
    if(left <= 0){
      if(num) num.textContent = t('social.ttlGone');
      if(prog) prog.style.strokeDashoffset = '56.55';
      expired = true;
    } else {
      if(num) num.textContent = left >= 60 ? Math.floor(left/60) + 'm' + String(left%60).padStart(2,'0') + 's' : left + 's';
      if(prog) prog.style.strokeDashoffset = String(56.55 * (1 - Math.min(1, left / ttlS)));
    }
  });
  if(expired){
    // 到期即刻从本地列表移除并重绘，随后再向守护进程对账（避免卡在「删除中…」）
    const ttl = state.social.ttl || 0;
    state.social.messages = (state.social.messages || []).filter(m => {
      const exp = ttl > 0 ? ((m.received_ms || m.ts_ms || 0) + ttl * 1000) : 0;
      return exp > now;
    });
    renderMessages();
    if(!tickCountdowns._pending){
      tickCountdowns._pending = true;
      setTimeout(() => { tickCountdowns._pending = false; if(state.social.sel) loadMessages().catch(()=>{}); }, 250);
    }
  }
}
function renderChatHead(){
  const c = state.social.channels.find(x => x.name === state.social.sel);
  $('chat-title').textContent = c ? c.name : t('social.chat.none');
  $('chat-badges').innerHTML = c ? ((c.public?`<span class="badge v">${t('social.public')}</span>`:`<span class="badge a">${t('social.anon')}</span>`) + ' <span class="badge">' + t('social.recvTag',{x: (c.receive||[]).join('/')||t('social.recvNone')}) + '</span>' + (c.anon && c.token ? ` <button class="sm ghost" onclick="copyAnonToken('${esc(c.token)}')" title="${esc(c.token)}">${t('social.copyToken')}</button>` : '')) : '';
  const others = c ? (c.members||[]).filter(m=>!m.self).map(m=>m.nickname) : [];
  $('chat-members').textContent = c ? (c.pending_join ? t('social.entPendingBanner') : t('social.chat.online',{names: others.length ? others.join(', ') : t('social.onlyMe')})) : '';
  const rb = $('chat-roster-btn');
  if (rb) {
    rb.hidden = !c;
    if (c) {
      const n = (c.pending_requests || 0);
      $('chat-roster-n').textContent = n ? `(${n})` : '';
      rb.title = t('social.rosterTip');
    }
  }
}
/* ---- 企业频道：成员名册与加入审批浮动图层 ---- */
window.openRoster = async (name) => {
  if (!name) return;
  state.social.rosterCh = name;
  openSdDialog('roster');
  try { await renderRoster(); } catch(e) { toast(e.message, 'err'); }
};
window.renderRoster = async () => {
  const name = state.social.rosterCh; if (!name) return;
  const out = await call('social','channel','members', name);
  const roleOf = (r) => (r.role === 'owner' ? t('social.roleOwner') : r.role === 'admin' ? t('social.roleAdmin') : t('social.roleMember'));
  const stOf = (r) => (r.status === 'approved' ? t('social.stApproved') : r.status === 'pending' ? t('social.stPending') : t('social.stRejected'));
  const my = out.my_role || 'member';
  const isMgr = my === 'owner' || my === 'admin';
  $('roster-sub').textContent = `${name} · ${t('social.myRole')}: ${roleOf({role:my})}${out.approval ? ' · ' + t('social.entApprovalShort') : ''}${out.readonly ? ' · ' + t('social.entReadonlyShort') : ''}`;
  const rows = (out.roster || []).map(r => {
    const stCls = r.status === 'pending' ? 'background:#c2410c;color:#fff' : (r.status === 'approved' ? 'background:#15803d;color:#fff' : '');
    const dot = r.online ? '🟢' : '⚪';
    let acts = '';
    if (isMgr && r.status === 'pending') acts += ` <button class="sm primary" onclick="rosterAct('approve', decodeURIComponent('${q(r.node_id)}'))">${t('social.actApprove')}</button> <button class="sm danger" onclick="rosterAct('deny', decodeURIComponent('${q(r.node_id)}'))">${t('social.actDeny')}</button>`;
    if (isMgr && r.status === 'approved' && !r.self && r.role !== 'owner') acts += ` <button class="sm danger" onclick="rosterAct('kick', decodeURIComponent('${q(r.node_id)}'))">${t('social.actKick')}</button>`;
    if (my === 'owner' && r.status === 'approved' && !r.self && r.role !== 'owner') acts += ` <button class="sm ghost" onclick="rosterAct('role', decodeURIComponent('${q(r.node_id)}'), '${r.role === 'admin' ? 'member' : 'admin'}')">${r.role === 'admin' ? t('social.actDemote') : t('social.actPromote')}</button>`;
    return `<div class="row" style="gap:6px;align-items:center;padding:4px 0;border-bottom:1px solid var(--line)">
      <span>${dot}</span><div style="flex:1;min-width:0"><b>${esc(r.nickname || t('social.unnamed'))}</b> <span class="sm muted">${window.SD&&SD.core&&SD.core.fields?SD.core.fields.render('node_id', r.node_id):esc(String(r.node_id).slice(0,10)+'…')}</span>
      <div class="sm muted">${roleOf(r)} · ${stOf(r)}</div></div>
      <span class="badge" style="${stCls}">${stOf(r)}</span>${acts}</div>`;
  }).join('');
  const banned = (out.banned || []).map(b => `<div class="row" style="gap:6px;padding:3px 0"><span class="sm muted" style="flex:1">${esc(String(b).slice(0,16))}…</span>${isMgr?`<button class="sm ghost" onclick="rosterAct('unban', decodeURIComponent('${q(b)}'))">${t('social.actUnban')}</button>`:''}</div>`).join('');
  $('roster-body').innerHTML = (rows || `<div class="empty">${t('social.rosterEmpty')}</div>`)
    + (banned ? `<div class="sm muted" style="margin-top:10px"><b>${t('social.bannedTitle')}</b></div>${banned}` : '')
    + (isMgr ? `<div class="hint" style="margin-top:8px">${t('social.rosterHint')}</div>` : '');
};
window.rosterAct = async (act, nodeId, role) => {
  const name = state.social.rosterCh; if (!name) return;
  try {
    if (act === 'role') await call('social','channel','role', name, nodeId, role);
    else await call('social','channel', act, name, nodeId);
    toast(t('social.rosterDone'), 'ok');
    await renderRoster(); await loadChannels();
  } catch(e) { toast(e.message, 'err'); }
};
/* ---- 随机默认值：创建/发起聊天无需手工填写，回车即可开启聊天 ---- */
const SD_CH_WORDS = ['星尘','夜航','极光','深空','雾海','回声','蓝图','量子','流星','暗礁','云隙','月台','微光','长风','浮岛','碎星'];
const SD_DESC_ZH = ['随便聊聊','匿名闲聊','摸鱼中','随便看看','夜聊','在线等'];
const SD_DESC_EN = ['just chatting','anonymous talk','taking a break','hangout','night talk','say hi'];
window.sdRand = (n) => { const a = new Uint32Array(n); (self.crypto && crypto.getRandomValues) ? crypto.getRandomValues(a) : a.fill(Math.floor(Math.random()*0xffffffff)); return a; };
window.sdHex = (len) => { const b = new Uint8Array(Math.ceil(len/2)); (self.crypto && crypto.getRandomValues) ? crypto.getRandomValues(b) : b.forEach((_,i,a)=>a[i]=Math.floor(Math.random()*256)); return Array.from(b, x => x.toString(16).padStart(2,'0')).join('').slice(0, len); };
window.randomChatDefaults = (force) => {
  const pick = (arr) => arr[sdRand(1)[0] % arr.length];
  const setv = (el, v) => { if (el && (force || !String(el.value).trim())) el.value = v; };
  setv($('new-ch-name'), pick(SD_CH_WORDS) + '-' + (100 + sdRand(1)[0] % 900));
  setv($('new-ch-desc'), pick(state.lang === 'zh' ? SD_DESC_ZH : SD_DESC_EN) + ' · ' + (1000 + sdRand(1)[0] % 9000));
  setv($('anon-name'), t('social.guestPrefix') + '-' + sdHex(4));
  setv($('anon-token'), sdHex(32));
  state.social.autoToken = $('anon-token') ? $('anon-token').value.trim() : '';
  // 回车 = 一键开启聊天：公开输入框 → 创建公开频道；匿名输入框 → 未改动随机令牌时创建匿名频道，粘贴了别的令牌则加入
  const onEnter = (el, fn) => {
    if (!el || el.dataset.sdEnter === '1') return;
    el.dataset.sdEnter = '1';
    el.addEventListener('keydown', e => { if (e.key === 'Enter' && !e.isComposing) { e.preventDefault(); fn(); } });
  };
  onEnter($('new-ch-name'), () => createChannel(false));
  onEnter($('new-ch-desc'), () => createChannel(false));
  const anonEnter = () => {
    const tok = ($('anon-token') && $('anon-token').value.trim()) || '';
    if (!tok) { randomChatDefaults(true); createChannel(true); }
    else if (tok === state.social.autoToken) createChannel(true);
    else joinAnon();
  };
  onEnter($('anon-name'), anonEnter);
  onEnter($('anon-token'), anonEnter);
};
window.copyAnonToken = (tok) => { try{ copyText(tok); }catch(e){} toast(t('social.tokenCopied'), 'ok'); };
window.createChannel = async (anon) => {
  const name = $('new-ch-name').value.trim();
  try{
    if(anon){
      const args = ['create','--anon'];
      const tok = $('anon-token').value.trim(); if(tok) args.push('--token', tok);
      const label = $('anon-name').value.trim(); if(label) args.push(label);
      const r = await call('social','channel',...args);
      toast(t('social.anonCreated',{ch:r.channel, tok:r.token}), 'ok');
      state.social.sel = r.channel;
      $('new-ch-name').value=''; $('new-ch-desc').value=''; $('anon-name').value=''; $('anon-token').value='';
      randomChatDefaults(false);   // 换一组新的随机默认值，随时可再次回车开新聊天
    } else {
      if(!name){ toast(t('social.needName'),'err'); return; }
      const args = ['create', name, '--receive', $('new-ch-recv').value, '--desc', $('new-ch-desc').value.trim()];
      if ($('new-ch-approval') && $('new-ch-approval').checked) args.push('--approval');
      if ($('new-ch-readonly') && $('new-ch-readonly').checked) args.push('--readonly');
      await call('social','channel',...args);
      toast(t('social.publicCreated',{name}), 'ok'); state.social.sel = name;
      $('new-ch-name').value=''; $('new-ch-desc').value='';
      randomChatDefaults(false);
    }
    closeSdDialog('channels');
    await loadChannels(); await loadMessages();
    setTimeout(() => { const el = $('msg-text'); if (el) try{ el.focus(); }catch(e){} }, 30);
  }catch(e){ toast(e.message,'err'); }
};
window.joinAnon = async () => {
  let token = $('anon-token').value.trim(); const label = $('anon-name').value.trim();
  if(!token){ toast(t('social.needToken'),'err'); return; }
  try{
    const args = ['join','--token',token]; if(label) args.push('--name', label);
    const r = await call('social','channel',...args);
    toast(t('social.joinedAnon',{name:r.joined}), 'ok'); state.social.sel = r.joined;
    $('anon-token').value=''; $('anon-name').value='';
    randomChatDefaults(false);
    closeSdDialog('channels');
    await loadChannels(); await loadMessages();
    setTimeout(() => { const el = $('msg-text'); if (el) try{ el.focus(); }catch(e){} }, 30);
  }catch(e){ toast(e.message,'err'); }
};
window.joinPublic = async (name) => {
  try{ const r = await call('social','channel','join', name); toast(r.pending_approval ? t('social.entJoinSent') : t('social.joinedPublic',{name:r.joined}), r.pending_approval ? 'ok' : 'ok'); state.social.sel = r.joined; closeSdDialog('discover'); closeSdDialog('channels'); await loadChannels(); await loadMessages(); }
  catch(e){ toast(e.message,'err'); }
};
window.discoverChannels = async (quiet) => {
  try{
    const out = await call('social','discover','--all');
    state.social.discovered = out.channels || [];
    renderDiscover();
  }catch(e){ if(!quiet) toast(e.message,'err'); }
};
function renderDiscover(){
  const ds = state.social.discovered;
  $('discover-list').innerHTML = ds.length ? `<table><thead><tr><th>${t('social.channels')}</th><th>${t('social.creator')}</th><th>${t('social.descCol')}</th><th>${t('social.members')}</th><th></th></tr></thead><tbody>${
    ds.map(d => {
      const joined = state.social.channels.some(c=>c.name===d.name);
      return `<tr><td><b>${esc(d.name)}</b></td><td>${esc(d.owner_nick)}</td><td class="sm muted">${esc(d.desc||'')}</td><td>${d.members}</td>
      <td>${joined?`<span class="badge g">${t('social.alreadyIn')}</span>`:`<button class="sm primary" onclick="joinPublic(decodeURIComponent('${q(d.name)}'))">${t('social.join')}</button>`}</td></tr>`;
    }).join('')}</tbody></table>` : `<div class="empty">${t('social.discoverEmpty')}</div>`;
}
window.sendText = async () => {
  const sel = state.social.sel;
  if(!sel){ toast(t('social.pickChannelFirst'),'err'); return; }
  if(state.social.pending.length){ await sendPendingFiles(); return; }
  if(state.social._sending) return;            // 防止回车连按 / 双击「发送」重复提交
  const input = $('msg-text');
  const text = input.value.trim();
  if(!text){ return; }
  state.social._sending = true;
  input.value = '';                             // 立即清空输入框：即使连按回车第二次也读不到同一段文本
  try{ await call('social','send', sel, text, '--client', sdClient()); await loadMessages(); }
  catch(e){ if(!input.value) input.value = text; toast(e.message,'err'); }
  finally{ state.social._sending = false; }
};

/* ---- 附件：＋ 选择 / 拖放 / 粘贴 → 流式上传到本机控制台 → social send-file ---- */
function addFiles(fileList){
  if(!fileList || !fileList.length) return;
  const sel = state.social.sel;
  if(!sel){ toast(t('social.pickChannelFirst'),'err'); return; }
  let added = 0;
  for(const f of fileList){
    state.social.pending.push({file:f, name:f.name || 'file.bin', size:f.size || 0, pct:null});
    added++;
  }
  if(added){ renderAttachList(); toast(t('social.queued',{n: state.social.pending.length}), 'ok'); }
}
window.onPickFiles = (fl) => addFiles(fl);
window.removePending = (idx) => { state.social.pending.splice(idx,1); renderAttachList(); };
function renderAttachList(){
  const box = $('attach-list'); if(!box) return;
  const list = state.social.pending || [];
  box.classList.toggle('hidden', !list.length);
  box.innerHTML = list.map((f,i) => `<span class="attach-chip" title="${esc(t('social.pendingTip'))}"><span>${/^image\//.test(f.file.type)?'🖼':/^video\//.test(f.file.type)?'🎞':/^audio\//.test(f.file.type)?'🎤':'📎'}</span><span class="nm">${esc(f.name)}</span><span class="dim">${fmtSize(f.size)}</span>${f.pct!=null?`<span class="pct">${f.pct}%</span>`:''}<button title="${esc(t('social.remove'))}" onclick="removePending(${i})" ${f.pct!=null?'disabled':''}>×</button></span>`).join('');
}
/* ---- 语音消息：浏览器录音（MediaRecorder）→ 作为音频附件发送 → 双方消息内直接播放 ---- */
let __rec = null, __recChunks = [], __recStart = 0, __recTimer = null, __recStream = null;
function pickVoiceMime(){
  const cands = [['audio/webm;codecs=opus','weba'],['audio/ogg;codecs=opus','ogg'],['audio/mp4','m4a'],['audio/webm','weba']];
  for(const [mime, ext] of cands){ if(window.MediaRecorder && MediaRecorder.isTypeSupported(mime)) return {mime, ext}; }
  return null;
}
function stopVoiceUi(){
  if(__recTimer){ clearInterval(__recTimer); __recTimer = null; }
  if(__recStream){ try{ __recStream.getTracks().forEach(tr => tr.stop()); }catch(e){} __recStream = null; }
  const btn = $('btn-voice'); if(btn && btn.classList.contains('recording')){ btn.classList.remove('recording'); btn.textContent = '🎤'; btn.title = t('social.voice'); }
  if(__rec && __rec.state === 'recording'){ try{ __rec.onstop = null; __rec.stop(); }catch(e){} }
  __rec = null; __recChunks = [];
}
window.toggleVoice = async () => {
  if(__rec && __rec.state === 'recording'){ try{ __rec.stop(); }catch(e){ stopVoiceUi(); } return; }
  if(!state.social.sel){ toast(t('social.pickChannelFirst'),'err'); return; }
  if(!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia || !window.MediaRecorder){ toast(t('social.voiceUnsupported'),'err'); return; }
  const pk = pickVoiceMime(); if(!pk){ toast(t('social.voiceUnsupported'),'err'); return; }
  let stream;
  try{ stream = await navigator.mediaDevices.getUserMedia({audio:true}); }
  catch(e){ toast(t('social.voiceDenied'),'err'); return; }
  try{
    __recChunks = []; __recStream = stream;
    const rec = new MediaRecorder(stream, {mimeType: pk.mime});
    __rec = rec; __recStart = Date.now();
    rec.ondataavailable = e => { if(e.data && e.data.size) __recChunks.push(e.data); };
    rec.onstop = () => {
      if(__recTimer){ clearInterval(__recTimer); __recTimer = null; }
      try{ stream.getTracks().forEach(tr => tr.stop()); }catch(e){}
      __recStream = null;
      const btn = $('btn-voice'); if(btn){ btn.classList.remove('recording'); btn.textContent = '🎤'; btn.title = t('social.voice'); }
      const chunks = __recChunks.slice();
      __rec = null; __recChunks = [];
      if(!__sdAlive) return;
      const blob = new Blob(chunks, {type: pk.mime});
      if(!blob.size){ toast(t('social.voiceEmpty'),'err'); return; }
      const d = new Date(), pad = n => String(n).padStart(2,'0');
      const fname = `voice-${d.getFullYear()}${pad(d.getMonth()+1)}${pad(d.getDate())}-${pad(d.getHours())}${pad(d.getMinutes())}${pad(d.getSeconds())}.${pk.ext}`;
      addFiles([new File([blob], fname, {type: pk.mime})]);
      sendPendingFiles();
    };
    rec.start();
    const btn = $('btn-voice'); if(btn){ btn.classList.add('recording'); btn.textContent = '⏹'; btn.title = t('social.voiceStop'); }
    __recTimer = setInterval(() => { const b = $('btn-voice'); if(b && __rec){ b.textContent = '⏹ ' + Math.floor((Date.now() - __recStart) / 1000) + 's'; } }, 500);
  }catch(e){ stopVoiceUi(); toast(String(e && e.message || e),'err'); }
};

function uploadFileChunked(file, channel, caption, onProgress){
  return new Promise((resolve, reject) => {
    const qs = 'channel=' + q(channel) + '&name=' + q(file.name || 'file.bin') + (caption ? '&text=' + q(caption) : '') + '&client=' + q(sdClient());
    const xhr = new XMLHttpRequest();
    xhr.open('POST', '/api/social/send-file?' + qs);
    xhr.setRequestHeader('X-Stardust-Token', TOKEN);
    xhr.setRequestHeader('Content-Type', 'application/octet-stream');
    xhr.upload.onprogress = e => { if(e.lengthComputable && onProgress) onProgress(Math.round(e.loaded / e.total * 100)); };
    xhr.onload = () => {
      let j = null; try{ j = JSON.parse(xhr.responseText); }catch(e){}
      if(j && j.ok) resolve(j.output || {});
      else reject(new Error((j && j.error) || ('HTTP ' + xhr.status)));
    };
    xhr.onerror = () => reject(new Error(t('toast.connectFail')));
    xhr.onabort = () => reject(new Error('aborted'));
    xhr.send(file);
  });
}
async function sendPendingFiles(){
  const sel = state.social.sel;
  if(!sel){ toast(t('social.pickChannelFirst'),'err'); return; }
  if(state.social._sendingFiles) return;        // 上传中重复点击/回车不会重复发送同一批文件
  state.social._sendingFiles = true;
  const list = state.social.pending.slice();
  const text = $('msg-text').value.trim();
  const input = $('msg-text');
  let done = 0;
  for(let i=0;i<list.length;i++){
    const f = list[i];
    f.pct = 0; renderAttachList();
    try{
      const r = await uploadFileChunked(f.file, sel, i===0 ? text : '', pct => { f.pct = pct; renderAttachList(); });
      done++;
      toast(t('social.uploading',{file:r.file||f.name, size:fmtSize(r.size||f.size), kind:r.kind||''}), 'ok');
    }catch(e){ toast(f.name + ': ' + e.message, 'err'); }
    f.pct = null;
  }
  // 已成功的从待发列表移除；全部结束则清空输入框
  state.social.pending = [];
  if(done && text) input.value = '';
  renderAttachList();
  state.social._sendingFiles = false;
  if(done) toast(t('social.sentFiles',{n:done}), 'ok');
  await loadMessages();
}

/* ================= 子模块界面生命周期（由主程序壳在加载/切换/卸载时调用） ================= */
let __sdAlive = true;
let __sdInited = false;
SD.on({
  show: async () => {
    const c = document.querySelector('.content'); if (c) c.classList.add('content-fixed');
    if (!__sdInited) {
      __sdInited = true;
      const chatCard = $('chat-card');
      if (chatCard) {
        ['dragenter','dragover'].forEach(ev => chatCard.addEventListener(ev, e => { e.preventDefault(); e.stopPropagation(); chatCard.classList.add('dragging'); }));
        chatCard.addEventListener('dragleave', e => { if(!e.relatedTarget || !chatCard.contains(e.relatedTarget)) chatCard.classList.remove('dragging'); });
        chatCard.addEventListener('drop', e => { e.preventDefault(); e.stopPropagation(); chatCard.classList.remove('dragging'); if(e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files.length) addFiles(e.dataTransfer.files); });
        chatCard.addEventListener('paste', e => { const fs = e.clipboardData && e.clipboardData.files; if(fs && fs.length){ e.preventDefault(); addFiles(fs); } });
      }
      // Esc 关闭当前浮动图层（仅当本模块实例存活时生效）
      document.addEventListener('keydown', e => {
        if (!__sdAlive || e.key !== 'Escape') return;
        const open = document.querySelector('.sd-modal:not([hidden])');
        if (open) { e.preventDefault(); open.hidden = true; }
      });
      const ttlWrapEl = $('ttl-wrap');
      if (ttlWrapEl) {
        ttlWrapEl.addEventListener('mouseenter', sdPlaceTtlPop);
        ttlWrapEl.addEventListener('focusin', sdPlaceTtlPop);
      }
      window.addEventListener('resize', sdPlaceTtlPop);
      window.addEventListener('scroll', () => { const w = $('ttl-wrap'); if (w && w.matches(':hover')) sdPlaceTtlPop(); }, true);
      setInterval(() => {
        __sdNextRefresh = Date.now() + SD_REFRESH_MS;
        sdUpdateRefreshCountdown();
        if (!__sdAlive || document.hidden || state.view !== 'social' || !state.social.sel) return;
        loadMessages().catch(()=>{});
      }, SD_REFRESH_MS);
      // 频道列表同样定时对账：另一个浏览器 / 另一个节点新建或同步来的频道自动出现（无需刷新页面）
      setInterval(async () => {
        if (!__sdAlive || document.hidden || state.view !== 'social') return;
        const hadSel = state.social.sel;
        try{ await loadChannels(); }catch(e){}
        if (!hadSel && state.social.sel) loadMessages().catch(()=>{});
      }, 3000);
      window.addEventListener('focus', () => { if (__sdAlive && state.view === 'social') { loadChannels().then(()=>{ if(state.social.sel) loadMessages(); }).catch(()=>{}); } });
      document.addEventListener('visibilitychange', () => { if (!document.hidden && __sdAlive && state.view === 'social') { loadChannels().then(()=>{ if(state.social.sel) loadMessages(); }).catch(()=>{}); } });
      setInterval(() => {
        if (!__sdAlive || document.hidden || state.view !== 'social') return;
        tickCountdowns();
        sdUpdateRefreshCountdown();
      }, 1000);
      sdUpdateRefreshCountdown();
    }
    randomChatDefaults(false);
    await loadSocial();
  },
  hide: () => { stopVoiceUi(); closeAllSdDialogs(); const c = document.querySelector('.content'); if (c) c.classList.remove('content-fixed'); },
  destroy: () => { __sdAlive = false; stopVoiceUi(); },
  lang: () => {
    const bs = $('btn-save-profile'); if (bs) bs.textContent = t('social.saveProfile');
    if (!state.social.channels) return;   // 频道数据还没加载时无需重绘（首次加载后 loadSocial 会渲染）
    sdSyncTtlBadge(state.social.ttl || 0);
    sdSyncSoundToggle();
    sdUpdateRefreshCountdown();
    renderAttachList(); renderMessages(); renderChatHead(); renderChannels(); renderDiscover();
  },
  event: (topic, P) => {
    const inView = state.view === 'social';
    if (topic.startsWith('social/message')) {
      const ch = P.channel;
      // 同一节点被多个浏览器共用：只有 client 为空（其他节点）或等于本浏览器会话才视为"自己发的"
      const mine = !!P.mine && (!P.client || P.client === sdClient());
      if(!mine) sdPlaySound('msg');        // 有新消息到达（别人/其他浏览器发来的）播放 msg.mp3
      if (inView) { if (ch === state.social.sel && !mine) loadMessages(); else if (ch && !mine) toast(`[${ch}] ${P.nickname||''}: ${P.text||t('ev.att')}`, 'ok'); }
      else if (!mine) toast(`[${ch}] ${P.nickname||''}: ${P.text||t('ev.att')}`, 'ok');
    } else if (topic.startsWith('social/channels')) {
      if (inView) loadChannels(); else if (P.auto_deleted) toast(t('ev.channelAutoDeleted',{name:P.auto_deleted}), 'ok');
    } else if (topic.startsWith('social/discover')) {
      if (inView) discoverChannels(true);
    } else if (topic.startsWith('social/members')) {
      if (inView) loadChannels();
    } else if (topic.startsWith('social/file')) {
      if (P.ok) toast(t('ev.fileReceived',{name:P.name, path:P.path}), 'ok'); else if (P.name) toast(t('ev.fileFailed',{name:P.name, error:P.error||''}), 'err');
      if (inView) loadMessages();
    } else if (topic.startsWith('social/upload_failed')) {
      toast(t('ev.uploadFailed',{error:P.error||''}), 'err');
    } else if (topic.startsWith('social/history')) {
      if (inView && P.channel === state.social.sel) loadMessages();
      else if (!inView && P.added) toast(`[${P.channel}] +${P.added} 条历史消息`, 'ok');
    } else if (topic.startsWith('social/ack')) {
      // 消息已被对端确认（可靠消息层）
    } else if (topic.startsWith('social/undelivered')) {
      toast(`[${P.channel}] 消息未送达：${P.reason || ''}`, 'err');
    } else if (topic.startsWith('social/expired')) {
      if (state.social.sel) loadMessages();
    }
  },
});

if(SD.core && SD.core.fields && SD.core.fields.register){
  SD.core.fields.register('channel', {
    icon: '⧉', label: '', hint: '复制频道名（公开频道可在发现/加入面板搜索；匿名频道请复制频道令牌）。',
    copied: '频道名已复制',
  });
}
