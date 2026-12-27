/* ---------------- 去重 ---------------- */
window.dedupScan = async (apply) => {
  const dirs = $('dd-dirs').value.split('\n').map(s=>s.trim()).filter(Boolean);
  if(!dirs.length){ toast(t('dedup.needDir'),'err'); return; }
  const args = ['scan', ...dirs, '--keep', $('dd-keep').value];
  if(apply) args.push('--apply'); else args.push('--dry-run');
  const trash = $('dd-trash').value.trim(); if(trash) args.push('--trash', trash);
  try{
    $('dd-result').innerHTML = `<div class="empty">${apply?t('dedup.applying'):t('dedup.scanning')}</div>`;
    const out = await call('dedup',...args);
    const items = out.items || [];
    $('dd-summary').textContent = apply
      ? t('dedup.sumApply',{n:out.applied||0, f:out.failed||0, size:fmtSize(out.freed_bytes||0)})
      : t('dedup.sumDry',{n:items.length, size:fmtSize(out.freed_bytes||0)});
    $('dd-result').innerHTML = items.length ? `<div style="max-height:52vh;overflow:auto"><table><thead><tr><th>${t('dedup.col.action')}</th><th>${t('dedup.col.result')}</th><th>${t('dedup.col.note')}</th></tr></thead><tbody>${
      items.map(it => {
        const action = it.action && it.action.Link ? `<span class="badge v">${t('dedup.linkTag')}</span>` : `<span class="badge a">${t('dedup.trashTag')}</span>`;
        return `<tr><td>${action}</td><td>${it.ok?`<span class="badge g">${t('dedup.ok')}</span>`:`<span class="badge r">${t('dedup.fail')}</span>`}</td><td class="mono">${esc(it.message||'')}</td></tr>`;
      }).join('')
    }</tbody></table></div>` : `<div class="empty">${t('dedup.none')}</div>`;
    toast(apply ? t('dedup.applyDone') : t('dedup.dryDone'), 'ok');
  }catch(e){ $('dd-result').innerHTML = `<div class="empty">${esc(e.message)}</div>`; toast(e.message,'err'); }
};

/* ================= 子模块界面生命周期 ================= */
SD.on({ show: async () => {} });
