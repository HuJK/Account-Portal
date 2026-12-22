// What a notification says (DESIGN §2.10), in the reader's language: shared by the page
// (app.js) and the service worker (sw.js), which shows it as a browser notification.

/* exported noticeTextFor */
function noticeTextFor(lang, n) {
  const tr = (zh, en) => (lang === 'en' ? en : zh);
  const fmtTime = (ts) => {
    if (!ts) return '—';
    const t = new Date(ts * 1000);
    const p = (x) => String(x).padStart(2, '0');
    return `${t.getFullYear()}-${p(t.getMonth() + 1)}-${p(t.getDate())} ${p(t.getHours())}:${p(t.getMinutes())}`;
  };
  const gib = (b) => `${Math.round((b / 1024 ** 3) * 10) / 10} GB`;
  const gpuWhen = (r) => (r.end_at == null ? tr(`${fmtTime(r.start_at)} 起，不設結束`, `from ${fmtTime(r.start_at)}, no end`) : `${fmtTime(r.start_at)} – ${fmtTime(r.end_at)}`);
  const JOB_KIND = { repair: tr('修正權限', 'Repair permissions'), import: tr('匯入舊資料夾', 'Import old folder'),
    rename: tr('改名', 'Rename'), remove: tr('刪除', 'Remove'), archive: tr('搬進垃圾桶', 'Move to the trash'), restore: tr('從垃圾桶還原', 'Restore from the trash'),
    measure: tr('計算大小', 'Measure'), purge: tr('永久刪除', 'Delete for good') };
  const d = n.data || {};
  const g = d.label || d.group;
  const vol = d.target ? d.target.split('/').pop() : d.volume;
  switch (n.kind) {
    // Something now waits for the reader's decision (DESIGN §2.10).
    case 'registration.asked': return tr(`${d.username} 申請加入 ${d.team}，等你審核`, `${d.username} asks to join ${d.team}; waiting for your decision`);
    case 'group.asked': return tr(`${d.by} 送出了專案「${d.group}」（${d.team}），等你審核`, `${d.by} submitted the project "${d.group}" (${d.team}) for your review`);
    case 'identity.asked': return tr(`${d.login} 申請身分「${d.name_zh}」，等你審核`, `${d.login} asks for the identity "${d.name_en}"; waiting for your decision`);
    case 'gpu.asked': {
      const parts = (d.parts || []).map((p) => `${p.host}${p.gpus.length ? ` GPU ${p.gpus.join(',')}` : tr('（只登入）', ' (log in only)')}`).join(tr('；', '; '));
      return d.change ? tr(`${d.by || '有人'}申請變更「${d.group}」的計畫（${parts}，${gpuWhen(d)}），等你審核`, `${d.by || 'Somebody'} asks to change the plan of "${d.group}" (${parts}, ${gpuWhen(d)}); waiting for your decision`)
        : tr(`${d.by || '有人'}替「${d.group}」申請了計畫（${parts}，${gpuWhen(d)}），等你審核`, `${d.by || 'Somebody'} asked for a plan for "${d.group}" (${parts}, ${gpuWhen(d)}); waiting for your decision`);
    }
    case 'registration.approved': return tr(`你在 ${d.team} 的註冊申請通過了：帳號 ${d.username}`, `Your registration with ${d.team} was approved: user ${d.username}`);
    case 'registration.rejected': return tr(`你在 ${d.team} 的註冊申請沒有通過${d.reason ? `：${d.reason}` : ''}`, `Your registration with ${d.team} was not approved${d.reason ? `: ${d.reason}` : ''}`);
    case 'group.approved': return tr(`專案群組「${g}」通過了${d.quota !== d.asked ? `，容量上限 ${d.quota ? gib(d.quota) : '不限'}（申請 ${d.asked ? gib(d.asked) : '不限'}）` : ''}`,
      `Project group "${g}" was approved${d.quota !== d.asked ? `, with ${d.quota ? gib(d.quota) : 'no limit'} (asked for ${d.asked ? gib(d.asked) : 'no limit'})` : ''}`);
    case 'group.rejected': return tr(`專案群組「${g}」沒有通過${d.reason ? `：${d.reason}` : ''}`, `Project group "${g}" was not approved${d.reason ? `: ${d.reason}` : ''}`);
    case 'member.added': return tr(`${d.by || '管理員'} 把你加進了專案群組「${g}」`, `${d.by || 'An admin'} added you to project group "${g}"`);
    case 'member.removed': return tr(`${d.by || '管理員'} 把你移出了專案群組「${g}」`, `${d.by || 'An admin'} removed you from project group "${g}"`);
    case 'group.invited': return tr(`${d.by || '有人'} 邀請你加入專案群組「${g}」（${d.team}），等你決定`, `${d.by || 'Somebody'} invites you to project group "${g}" (${d.team}); yours to decide`);
    case 'invitation.accepted': return tr(`${d.user} 接受了邀請，加入專案群組「${g}」`, `${d.user} accepted and joined project group "${g}"`);
    case 'invitation.declined': return tr(`${d.user} 拒絕了加入專案群組「${g}」的邀請`, `${d.user} declined to join project group "${g}"`);
    case 'job.done': case 'job.failed': case 'job.cancelled': {
      // A rename into another directory is a move (DESIGN §10.4); `path` is where it was.
      const dir = (p) => (p || '').split('/').slice(0, -1).join('/');
      const moved = d.job === 'rename' && d.target && d.path && dir(d.target) !== dir(d.path);
      const what = `${moved ? tr('移動', 'Move') : JOB_KIND[d.job] || d.job}「${d.job === 'rename' || d.job === 'restore' ? vol : d.volume}」${!moved ? '' : dir(d.target) ? tr(`到 ${dir(d.target)}`, ` to ${dir(d.target)}`) : tr('到最上層', ' to the top level')}`;
      const how = n.kind === 'job.done' ? tr('完成了', 'is done') : n.kind === 'job.cancelled' ? tr('已取消', 'was cancelled') : tr('沒有完成', 'did not finish');
      const more = n.kind === 'job.failed' && (d.message || d.problems) ? `：${d.message || tr(`${d.problems} 個問題`, `${d.problems} problems`)}` : '';
      return `${what} ${how}${more}`;
    }
    case 'identity.added': return tr(`${d.by || '管理員'} 給了你身分「${d.name_zh}」${d.expires_at ? `，到 ${fmtTime(d.expires_at)}` : ''}`,
      `${d.by || 'An admin'} gave you the identity "${d.name_en}"${d.expires_at ? `, until ${fmtTime(d.expires_at)}` : ''}`);
    case 'identity.removed': return tr(`${d.by || '管理員'} 拿掉了你的身分「${d.name_zh}」`, `${d.by || 'An admin'} took the identity "${d.name_en}" from you`);
    case 'identity.approved': return tr(`你申請的身分「${d.name_zh}」通過了${d.expires_at ? `，到 ${fmtTime(d.expires_at)}` : ''}`,
      `Your request for the identity "${d.name_en}" was approved${d.expires_at ? `, until ${fmtTime(d.expires_at)}` : ''}`);
    case 'identity.rejected': return tr(`你申請的身分「${d.name_zh}」沒有通過${d.reason ? `：${d.reason}` : ''}`, `Your request for the identity "${d.name_en}" was not approved${d.reason ? `: ${d.reason}` : ''}`);
    case 'identity.ending': return tr(`你的身分「${d.name_zh}」將在 ${fmtTime(d.expires_at)} 到期`, `Your identity "${d.name_en}" ends on ${fmtTime(d.expires_at)}`);
    case 'identity.member_ending': return tr(`${d.login} 的身分「${d.name_zh}」將在 ${fmtTime(d.expires_at)} 到期`, `${d.login}'s identity "${d.name_en}" ends on ${fmtTime(d.expires_at)}`);
    case 'gpu.approved': case 'gpu.allocated': case 'gpu.rejected': case 'gpu.released': case 'gpu.ending': case 'gpu.ended': case 'gpu.taken_back': case 'gpu.changed': {
      // A plan (v0.33) names its servers each with its GPUs; one claim before had a host.
      const parts = d.parts ? d.parts.map((p) => `${p.host}${p.gpus.length ? ` GPU ${p.gpus.join(',')}` : tr('（只登入）', ' (log in only)')}`).join(tr('；', '; ')) : null;
      const what = parts ? tr(`「${d.group}」的計畫（${parts}）`, `the plan of "${d.group}" (${parts})`)
        : (d.gpus || []).length ? tr(`「${d.group}」在 ${d.host} 的 GPU ${d.gpus.join(',')}`, `GPU ${d.gpus.join(',')} on ${d.host} for "${d.group}"`)
        : tr(`「${d.group}」登入 ${d.host}`, `logging in to ${d.host} for "${d.group}"`);
      if (n.kind === 'gpu.changed') return tr(`${d.by || '有人'}改了${what}（${gpuWhen(d)}）`, `${d.by || 'Somebody'} changed ${what} (${gpuWhen(d)})`);
      if (d.change && n.kind === 'gpu.approved') return tr(`${what}的變更通過了（${gpuWhen(d)}）`, `The change of ${what} was approved (${gpuWhen(d)})`);
      if (d.change && n.kind === 'gpu.rejected') return tr(`${what}的變更沒有通過${d.reason ? `：${d.reason}` : ''}`, `The change of ${what} was not approved${d.reason ? `: ${d.reason}` : ''}`);
      if (n.kind === 'gpu.taken_back') return tr(`「${d.group}」在 ${d.host} 的 GPU ${(d.taken || []).join(',')} 被收回了`, `GPU ${(d.taken || []).join(',')} on ${d.host} was taken back from "${d.group}"`);
      const when = gpuWhen(d);
      if (n.kind === 'gpu.approved') return tr(`${what}（${when}）的申請通過了`, `The request for ${what} (${when}) was approved`);
      if (n.kind === 'gpu.allocated') return tr(`${d.by || '管理員'}分配了${what}（${when}）`, `${d.by || 'An admin'} allocated ${what} (${when})`);
      if (n.kind === 'gpu.rejected') return tr(`${what}的申請沒有通過${d.reason ? `：${d.reason}` : ''}`, `The request for ${what} was not approved${d.reason ? `: ${d.reason}` : ''}`);
      if (n.kind === 'gpu.released') return tr(`${what}已提前結束`, `${what} was ended early`);
      if (n.kind === 'gpu.ending') return tr(`${what}將在 ${d.within === 'hour' ? '一小時' : '一天'}內到期（${fmtTime(d.end_at)}），需要的話可以編輯計畫延後結束`,
        `${what} ends within ${d.within === 'hour' ? 'an hour' : 'a day'} (${fmtTime(d.end_at)}); edit the plan for a later end if needed`);
      return tr(`${what}已到期`, `${what} has ended`);
    }
    default: return n.kind;
  }
}
