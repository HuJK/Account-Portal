// Account Portal web interface. A client of the Management API (/api/v1) and nothing more:
// every permission is checked by the server, the page only decides which buttons to offer.
// No build step, no dependencies. Text always goes in through textContent, never as HTML.
'use strict';

const API = '/api/v1';

// ---- language --------------------------------------------------------------------------
// Two languages, Traditional Chinese and English. Translations sit inline: tr(zh, en).

const LANG = (() => {
  try {
    const saved = localStorage.getItem('portal.lang');
    if (saved === 'zh' || saved === 'en') return saved;
  } catch { /* storage blocked */ }
  return String(navigator.language || '').toLowerCase().startsWith('zh') ? 'zh' : 'en';
})();
document.documentElement.lang = LANG === 'en' ? 'en' : 'zh-Hant';

function tr(zh, en) { return LANG === 'en' ? en : zh; }

function setLang(lang) {
  try { localStorage.setItem('portal.lang', lang); } catch { /* storage blocked */ }
  location.reload();
}

// A small button that switches to the other language.
const langSwitch = (cls = 'ghost small') => h('button', { type: 'button', class: cls, lang: LANG === 'en' ? 'zh-Hant' : 'en',
  onclick: () => setLang(LANG === 'en' ? 'zh' : 'en') }, LANG === 'en' ? '中文' : 'English');

// ---- DOM -------------------------------------------------------------------------------

const PROPS = new Set(['value', 'checked', 'disabled', 'selected', 'hidden', 'readOnly', 'required', 'open', 'multiple', 'indeterminate']);

function h(tag, attrs, ...kids) {
  const el = document.createElement(tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (v == null || v === false) continue;
      if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
      else if (k === 'class') el.className = v;
      else if (k === 'vars') for (const [name, val] of Object.entries(v)) el.style.setProperty(name, val);
      else if (PROPS.has(k)) el[k] = v;
      else el.setAttribute(k, v === true ? '' : String(v));
    }
  }
  add(el, kids);
  return el;
}

function add(el, kids) {
  for (const kid of kids) {
    if (kid == null || kid === false) continue;
    if (Array.isArray(kid)) add(el, kid);
    else el.append(kid instanceof Node ? kid : String(kid));
  }
}

const link = (path, ...kids) => h('a', { href: '#' + path }, ...kids);
const badge = (text, kind) => h('span', { class: 'badge' + (kind ? ' ' + kind : '') }, text);
const mono = (text) => h('code', null, text);
const go = (path) => { location.hash = '#' + path; };

function fmtTime(ts) {
  if (!ts) return '—';
  const d = new Date(ts * 1000);
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

const MODE = { rw: tr('讀寫', 'read-write'), ro: tr('唯讀', 'read only'), none: tr('無', 'none') };
/** What team-everyone is, where its page says so (DESIGN §2.4). */
const EVERYONE_TEXT = tr('team-everyone：建 team 時一起建立，team 裡每個人都在裡面；不能刪除，owner 是 root。存放區、GPU、容量上限和一般群組一樣。',
  'team-everyone: made with the team, with everybody of the team in it; it cannot be deleted, and its owner is root. Volumes, GPUs and quota work as for any group.');
const POLICY = { managers: tr('管理者', 'managers'), members: tr('成員', 'members'), everyone: tr('team 內所有人', 'everyone in the team') };
const REG_MODE = { closed: tr('關閉', 'closed'), approval: tr('需審核', 'needs approval'), open: tr('開放', 'open') };
const REG_STATUS = { pending: tr('等候審核', 'pending'), approved: tr('已核准', 'approved'), rejected: tr('已拒絕', 'rejected') };

// Contact fields kept in `extra` (portal-types::profile::CONTACT_KEYS), in form order.
const CONTACTS = [
  ['line_id', 'Line ID'],
  ['line_display_name', tr('Line 顯示名稱', 'Line display name')],
  ['facebook_id', 'Facebook ID'],
  ['telegram_id', 'Telegram ID'],
  ['whatsapp_id', 'WhatsApp ID'],
];

// Profile fields of a user record (or of nothing, for a blank form).
function profileFields(u = {}) {
  const extra = u.extra || {};
  return [
    { name: 'full_name', label: tr('姓名', 'Full name'), value: u.full_name },
    { name: 'student_id', label: tr('學號／員工編號 *', 'Student / employee ID *'), value: u.student_id, inputmode: 'numeric',
      hint: tr('數字，在 team 的 uid 範圍內，不能和別人重複；新建時就是 uid', 'A number inside the team\'s uid range that nobody else has; it becomes the uid of a new user') },
    { name: 'email', label: 'Email', value: u.email },
    { name: 'phone', label: tr('電話', 'Phone'), value: u.phone },
    ...CONTACTS.map(([k, label]) => ({ name: 'c_' + k, label, value: extra[k] ?? '' })),
  ];
}

// The PATCH body for what changed; contacts are sent as the whole `extra` object.
function profilePatch(u, v) {
  const patch = {};
  for (const k of ['full_name', 'student_id', 'email', 'phone']) if (v[k] !== undefined && v[k] !== (u[k] ?? '')) patch[k] = v[k];
  const extra = { ...(u.extra || {}) };
  let changed = false;
  for (const [k] of CONTACTS) {
    const val = v['c_' + k];
    if (val === undefined || val === (extra[k] ?? '')) continue;
    changed = true;
    if (val) extra[k] = val;
    else delete extra[k];
  }
  if (changed) patch.extra = extra;
  return patch;
}

function joinPath(...parts) {
  return '/' + parts.join('/').split('/').filter(Boolean).join('/');
}
const nfsTarget = (storage, path) => `${storage.nfs_host}:${joinPath(storage.nfs_path, path || '')}`;
/** Where people find a volume on the servers, when the storage says (e.g. /data/nas07/Dataset). */
const serverPath = (storage, path) => (storage && storage.server_path ? joinPath(storage.server_path, path || '') : null);
/** A volume's location to show and copy: on the servers when known, otherwise on the NAS. */
function whereCell(storage, path) {
  const at = serverPath(storage, path);
  const text = at || nfsTarget(storage, path);
  return [mono(text), at ? null : h('span', { class: 'faint' }, tr('（NAS）', ' (NAS)')), ' ', copyButton(text)];
}

function parseRanges(text) {
  const out = [];
  for (const part of text.split(/[,\s]+/).filter(Boolean)) {
    const m = /^(\d+)\s*-\s*(\d+)$/.exec(part);
    if (!m) throw new Error(tr(`看不懂「${part}」：格式是 起-訖，例如 60000-60999`, `Cannot read "${part}": the format is start-end, e.g. 60000-60999`));
    out.push([Number(m[1]), Number(m[2])]);
  }
  return out;
}
const showRanges = (r) => (r || []).map(([lo, hi]) => `${lo}-${hi}`).join(', ');

// ---- API -------------------------------------------------------------------------------

class ApiError extends Error {
  constructor(status, message, retryAfter, outside) {
    super(message);
    this.status = status;
    this.retryAfter = retryAfter;
    /** Asked from outside the trusted networks, where only registering is open (DESIGN §8). */
    this.outside = !!outside;
  }
}

async function api(method, path, body) {
  const opts = { method, headers: {}, credentials: 'same-origin' };
  if (body !== undefined) {
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(body);
  }
  let res;
  try {
    res = await fetch(API + path, opts);
  } catch {
    throw new ApiError(0, tr('連不上伺服器', 'Cannot reach the server'));
  }
  const text = res.status === 204 ? '' : await res.text();
  let data = null;
  if (text) {
    try { data = JSON.parse(text); } catch { data = null; }
  }
  if (!res.ok) {
    const err = new ApiError(res.status, (data && data.error) || res.statusText, res.headers.get('Retry-After'), res.status === 403 && data && data.outside);
    if (err.outside && me) {
      // Signed in inside, now asking from outside (a laptop that moved).
      me = null;
      render();
    } else if (res.status === 401 && path !== '/auth/login' && me) {
      me = null;
      toast(tr('登入已過期，請重新登入', 'Your session has expired, please sign in again'), 'error');
      render();
    }
    throw err;
  }
  return data;
}

function describe(err) {
  if (!(err instanceof ApiError)) return err.message || String(err);
  switch (err.status) {
    case 0: return err.message;
    case 401: return tr('帳號或密碼不對', 'Wrong account or password');
    case 403: return tr('沒有權限做這件事', 'You are not allowed to do this');
    case 404: return tr(`找不到：${err.message}`, `Not found: ${err.message}`);
    case 409: {
      if (err.message === 'conflict: this account is disabled') return tr('這個帳號已停用，請找管理員', 'This account is disabled; ask an administrator');
      // Turned down by the team's request rules (DESIGN §11.2): the items it is over.
      const m = /^conflict: turned down by the team's rules: (.*)$/.exec(err.message);
      if (m) {
        return tr('依 team 的規則自動拒絕：', 'Turned down by the team\'s rules: ') + m[1].split('; ').map((x) => {
          const [k, n] = x.split(' > ');
          return RULE_ITEM[k] && RULE_ITEM[k].reject ? RULE_ITEM[k].reject.replace('{n}', n) : x;
        }).join(tr('；', '; '));
      }
      return err.message;
    }
    case 422: return err.message;
    case 429: return tr(`嘗試太多次，請 ${err.retryAfter || '幾'} 秒後再試`, `Too many attempts, try again in ${err.retryAfter || 'a few'} seconds`);
    case 501: return tr(`尚未實作：${err.message}`, `Not implemented yet: ${err.message}`);
    default: return tr(`伺服器錯誤（${err.status}）：${err.message}`, `Server error (${err.status}): ${err.message}`);
  }
}

// ---- toasts and dialogs ----------------------------------------------------------------

function toast(message, kind) {
  const el = h('div', { class: 'toast' + (kind ? ' ' + kind : '') }, message);
  document.getElementById('toasts').append(el);
  setTimeout(() => el.remove(), kind === 'error' ? 7000 : 3500);
}

function openDialog(title, ...body) {
  const dlg = h('dialog', null,
    h('div', { class: 'dlg-head' },
      h('h2', null, title),
      h('button', { class: 'ghost', type: 'button', 'aria-label': tr('關閉', 'Close'), onclick: () => dlg.close() }, '✕')),
    h('div', { class: 'dlg-body' }, ...body));
  dlg.addEventListener('close', () => dlg.remove());
  document.body.append(dlg);
  dlg.showModal();
  return dlg;
}

// A field: {name, label, type, value, hint, placeholder, options, wide, required, readonly, list, autocomplete, rows}
function field(f) {
  const common = { name: f.name, id: 'f-' + f.name + '-' + (++field.n), required: f.required, readOnly: f.readonly,
    placeholder: f.placeholder, autocomplete: f.autocomplete || 'off', spellcheck: 'false', inputmode: f.inputmode };
  if (f.type === 'checkbox') {
    return h('label', { class: 'check' + (f.wide ? ' wide' : '') },
      h('input', { ...common, type: 'checkbox', checked: !!f.value }),
      h('span', null, f.label, f.hint ? h('small', null, f.hint) : null));
  }
  let input;
  if (f.type === 'select') {
    input = h('select', common, f.options.map(([v, label]) => h('option', { value: v, selected: String(f.value ?? '') === String(v) }, label)));
  } else if (f.type === 'textarea') {
    input = h('textarea', { ...common, rows: f.rows || 4, value: f.value ?? '' });
  } else {
    input = h('input', { ...common, type: f.type || 'text', value: f.value ?? '', list: f.list,
      min: f.type === 'number' ? 0 : null });
  }
  return h('label', { class: 'field' + (f.wide ? ' wide' : '') },
    h('span', null, f.label), input, f.hint ? h('small', null, f.hint) : null);
}
field.n = 0;

// A project has an id (the group name on the machines) and a display name (DESIGN §2.6).
const GROUP_ID = /^[a-z_][a-z0-9_-]{0,31}$/;
const groupLabel = (g) => g.display_name || g.name;
/** A person as people know them: `alice(Alice Wang)`; the username alone without a full name. */
const personLabel = (username, fullName) => (fullName ? `${username}(${fullName})` : username);
const VISIBILITY = { public: tr('公開', 'Public'), public_read: tr('公開可讀', 'Public read'), private: tr('私密', 'Private') };
const VIS_OPTIONS = [
  ['public_read', tr('公開可讀：其他人可以讀', 'Public read: others can read')],
  ['public', tr('公開：其他人可以讀寫', 'Public: others can read and write')],
  ['private', tr('私密：只有成員', 'Private: members only')],
];
const VIS_HINT = tr('新存放區的「其他人」權限照這個，之後也不能調得比它寬；改得更嚴格時，現有存放區會一起降下來',
  'New volumes give "others" this access and can never be set wider; making it stricter lowers existing volumes too');
// The most a volume of this group may give others (DESIGN §10.2); user groups have no ceiling.
const otherCeiling = (g) => (!g || g.kind === 'user' ? ['none', 'ro', 'rw'] : { public: ['none', 'ro', 'rw'], public_read: ['none', 'ro'], private: ['none'] }[g.visibility] || ['none', 'ro', 'rw']);

/** GitHub-style id from a display name: lower case ASCII, anything else becomes '-'. */
function slugify(text) {
  let s = text.normalize('NFKD').replace(/[\u0300-\u036f]/g, '').toLowerCase()
    .replace(/[^a-z0-9_-]+/g, '-').replace(/-{2,}/g, '-').replace(/^-+|-+$/g, '');
  if (/^[0-9-]/.test(s)) s = 'p-' + s;
  return s.slice(0, 32).replace(/-+$/, '');
}

/** A private project's id, which says nothing on the machines (DESIGN §2.9): proj- and 8 random letters or digits. */
function privateId() {
  const abc = 'abcdefghijklmnopqrstuvwxyz0123456789';
  return 'proj-' + Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => abc[b % abc.length]).join('');
}

/** The id field follows the display name as it is typed, or is a private id while the visibility is
 * private, until somebody types into the id. */
function autoId(form) {
  const shown = form.elements.display_name;
  const id = form.elements.name;
  const vis = form.elements.visibility;
  if (!shown || !id) return;
  let manual = id.value !== '';
  const hidden = privateId();
  const fill = () => { if (!manual) id.value = vis && vis.value === 'private' ? hidden : slugify(shown.value); };
  id.addEventListener('input', () => { manual = id.value !== ''; });
  shown.addEventListener('input', fill);
  if (vis) vis.addEventListener('input', fill);
  fill();
}

function checkGroupId(id) {
  if (!GROUP_ID.test(id)) throw new Error(tr('id 只能用小寫英數、- 與 _，以字母或 _ 開頭，最多 32 字元；名稱沒有英文字母時請自己填 id',
    'The id may only use lower-case letters, digits, - and _, must start with a letter or _, at most 32 characters; fill in the id yourself if the name has no Latin letters'));
}

// What a project is for and how much it may use (DESIGN §2.9). Sizes are typed as "500GB",
// "1TB", "10 TB" or a plain number of GB, a TB being 1024 GB; 0 means no limit. A new project
// gets 1 TB, a person's own group 100 GB.
const GIB = 1024 ** 3;
const DEFAULT_QUOTA_GB = 1024;
const SIZE_UNIT = { '': GIB, b: 1, k: 1024, m: 1024 ** 2, g: GIB, t: 1024 ** 4, p: 1024 ** 5 };
/** "1TB", "500 GB", "1.5t", "2048" (GB) → bytes; "" → null. */
function parseSize(text) {
  const s = String(text ?? '').trim().toLowerCase().replace(/[,\s]/g, '');
  if (s === '') return null;
  const m = /^(\d+(?:\.\d+)?)(b|[kmgtp](?:i?b)?)?$/.exec(s);
  if (!m) throw new Error(tr(`看不懂「${text}」：請填像 500GB、1TB、10TB 這樣的大小`, `Cannot read "${text}": give a size like 500GB, 1TB or 10TB`));
  return Math.round(Number(m[1]) * SIZE_UNIT[(m[2] || '')[0] || '']);
}
/** How a size goes back into a form: in GB, the way the default reads. */
const sizeInput = (bytes) => `${Math.round((bytes / GIB) * 100) / 100} GB`;
const NO_LIMIT = /^(0|不限|無上限|unlimited|none|no ?limit)$/i;
const quotaText = (bytes) => (bytes ? sizeText(bytes) : tr('不限', 'no limit'));
/** A quota field's text → bytes, 0 for no limit; empty is the default. */
const quotaBytes = (v) => {
  const text = String(v ?? '').trim();
  if (text === '') return DEFAULT_QUOTA_GB * GIB;
  if (NO_LIMIT.test(text.replace(/\s+/g, ' '))) return 0;
  return parseSize(text);
};
const descriptionField = (value = '') => ({ name: 'description', label: tr('用途說明', 'What it is for'), type: 'textarea', rows: 3, value, wide: true,
  placeholder: tr('例：Taiwanese ASR 的訓練資料與模型', 'e.g. training data and models for Taiwanese ASR') });
const quotaField = (bytes, hint) => ({ name: 'quota', label: tr('容量上限（0 = 不限）', 'Quota (0 = no limit)'),
  value: bytes == null ? `${DEFAULT_QUOTA_GB} GB` : bytes === 0 ? '0' : sizeInput(bytes), placeholder: '1024 GB', hint });
const ID_HINT = tr('節點上的群組名稱，誰都看得到（getent group）；私密專案預設填 proj- 加亂碼',
  'The group name on the machines, which anyone there can see (getent group); a private project gets proj- and random letters');
const GROUP_NAME_FIELDS = [
  { name: 'display_name', label: tr('名稱', 'Name'), required: true, wide: true },
  { name: 'name', label: 'id', required: true, wide: true, hint: ID_HINT },
  { name: 'visibility', label: tr('可見度', 'Visibility'), type: 'select', value: 'private', options: VIS_OPTIONS, wide: true },
];

function readForm(form, fields) {
  const out = {};
  for (const f of fields) {
    const el = form.elements[f.name];
    if (!el) continue;
    if (f.type === 'checkbox') out[f.name] = el.checked;
    else if (f.type === 'number') out[f.name] = el.value.trim() === '' ? null : Number(el.value);
    else if (f.type === 'password') out[f.name] = el.value;
    else out[f.name] = el.value.trim();
  }
  return out;
}

// A form that calls `onSubmit(values)` and shows its error in place.
function makeForm({ fields, submitText = tr('儲存', 'Save'), danger = false, onSubmit, extra, cancel, columns = 2 }) {
  const error = h('div', { class: 'form-error', hidden: true });
  const button = h('button', { class: danger ? 'danger' : 'primary', type: 'submit' }, submitText);
  const body = columns === 2
    ? h('div', { class: 'fields' }, fields.map(field))
    : fields.map(field);
  const form = h('form', { novalidate: true }, body, extra, error,
    h('div', { class: 'form-actions' }, cancel, button));
  form.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    error.hidden = true;
    button.disabled = true;
    try {
      await onSubmit(readForm(form, fields), form);
    } catch (e) {
      error.textContent = describe(e);
      error.hidden = false;
    } finally {
      button.disabled = false;
    }
  });
  return form;
}

function formDialog({ title, intro, fields, submitText, danger, onSubmit, columns }) {
  let dlg;
  const form = makeForm({
    fields, submitText, danger, columns,
    cancel: h('button', { type: 'button', onclick: () => dlg.close() }, tr('取消', 'Cancel')),
    onSubmit: async (values, f) => {
      await onSubmit(values, f);
      dlg.close();
    },
  });
  dlg = openDialog(title, intro ? h('p', null, intro) : null, form);
  const first = form.querySelector('input:not([readonly]), select, textarea');
  if (first) first.focus();
  return dlg;
}

// Asks before something that cannot be undone. With `typed`, the user must type that text.
function confirmAction({ title, message, confirmText = tr('確定', 'Confirm'), typed, onConfirm }) {
  const fields = typed ? [{ name: 'typed', label: tr(`輸入「${typed}」確認`, `Type "${typed}" to confirm`), wide: true, autocomplete: 'off' }] : [];
  formDialog({
    title, intro: message, fields, submitText: confirmText, danger: true, columns: 1,
    onSubmit: async (v) => {
      if (typed && v.typed !== typed) throw new Error(tr('輸入的文字不符', 'The text does not match'));
      await onConfirm(v.typed);
    },
  });
}

// A text block with a copy button; the clipboard API needs a secure context, so selecting
// the text is the fallback.
function copyBlock(text) {
  const box = h('div', { class: 'secret' }, text);
  const copy = h('button', { type: 'button', onclick: async () => {
    try {
      await navigator.clipboard.writeText(text);
      copy.textContent = tr('已複製', 'Copied');
    } catch {
      const r = document.createRange();
      r.selectNodeContents(box);
      getSelection().removeAllRanges();
      getSelection().addRange(r);
      copy.textContent = tr('已選取，按 Ctrl+C 複製', 'Selected, press Ctrl+C to copy');
    }
  } }, tr('複製', 'Copy'));
  return [box, h('div', { class: 'form-actions' }, copy)];
}

function secretDialog(title, secret, note) {
  openDialog(title, h('p', null, note), ...copyBlock(secret));
}

// One text box and a button on one line, for adding a name to a list.
function inlineAdd({ placeholder, list, label, onAdd, buttonText = tr('加入', 'Add') }) {
  const input = h('input', { type: 'text', placeholder, list, autocomplete: 'off', spellcheck: 'false', 'aria-label': label });
  const button = h('button', { type: 'submit' }, buttonText);
  const form = h('form', { class: 'inline-add', novalidate: true }, input, button);
  form.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const v = input.value.trim();
    if (!v) return input.focus();
    button.disabled = true;
    try {
      await onAdd(v);
    } finally {
      button.disabled = false;
    }
  });
  return form;
}

// Runs an action, reports the result, then redraws the page.
async function act(fn, done) {
  try {
    await fn();
    if (done) toast(done);
    await refresh();
  } catch (e) {
    toast(describe(e), 'error');
  }
}

// ---- session and roles -----------------------------------------------------------------

let me = null;
const teamCache = new Map();
let orgCache = null;
let adminTeamsCache = null;

async function loadMe() {
  me = await api('GET', '/me');
  teamCache.clear();
  orgCache = null;
  adminTeamsCache = null;
}

const isSys = () => me.account.is_system_admin;
const orgAdmin = (orgId) => isSys() || me.org_admin_of.includes(orgId);
const teamAdmin = (team) => orgAdmin(team.org_id) || me.team_admin_of.includes(team.id);
const anyAdmin = () => isSys() || me.org_admin_of.length > 0 || me.team_admin_of.length > 0;
const myUserIn = (teamId) => me.users.find((u) => u.team_id === teamId);
// A team admin may do everything in the team; a role gives single permissions (DESIGN §3.1).
const can = (team, permission) => teamAdmin(team) || ((me.team_perms || {})[team.id] || []).includes(permission);
const GROUP_STATUS = { pending: [tr('等待審核', 'waiting for approval'), 'warn'], rejected: [tr('未通過', 'not approved'), 'danger'] };
const statusBadge = (g) => (GROUP_STATUS[g.status] ? badge(GROUP_STATUS[g.status][0], GROUP_STATUS[g.status][1]) : null);
/** A private project group: only those in it, and those who look after the team's groups, see it. */
const privateBadge = () => h('span', { class: 'badge', title: tr('只有成員和管理專案群組的人看得到', 'Only its members and whoever looks after the team\'s groups see it') }, tr('私密', 'private'));
const ROLE_NAME = { reviewer: tr('審核員', 'Reviewer'), auditor: tr('稽核員', 'Auditor') };
const ROLE_NOTE = { reviewer: tr('審核註冊申請與新專案群組的申請。', 'Decides registration requests and requests for new project groups.'), auditor: tr('可以看這個 team 的稽核紀錄。', 'Reads the team\'s audit log.') };
const PERMISSION = { 'users.manage': tr('管理 user', 'manage users'), 'users.host_groups': tr('設定 docker / sudo', 'set docker / sudo'), 'groups.manage': tr('管理專案群組與存放區', 'manage project groups and volumes'),
  'groups.approve': tr('審核新專案群組', 'approve new project groups'), 'registrations.decide': tr('審核註冊', 'decide registrations'), 'tokens.manage': tr('管理機器 token', 'manage machine tokens'),
  'import.run': tr('批量匯入', 'bulk import'), 'audit.view': tr('看稽核紀錄', 'read the audit log'), 'gpus.approve': tr('審核 GPU 申請', 'approve GPU requests'),
  'groups.add_members': tr('直接把人加進專案群組（不必對方同意）', 'put people in project groups without asking them') };

async function team(id) {
  if (!teamCache.has(id)) teamCache.set(id, await api('GET', `/teams/${id}`));
  return teamCache.get(id);
}

// Full names by username of a team's users, for showing who somebody is; kept a minute, so
// walking a file tree does not fetch them for every folder.
const peopleCache = new Map();
async function teamPeople(id) {
  const hit = peopleCache.get(id);
  if (hit && Date.now() - hit.at < 60000) return hit.names;
  const users = await api('GET', `/teams/${id}/users`).catch(() => []);
  const names = new Map(users.map((u) => [u.username, u.full_name || '']));
  peopleCache.set(id, { at: Date.now(), names });
  return names;
}

async function orgs() {
  if (!orgCache) orgCache = await api('GET', '/orgs');
  return orgCache;
}

// Teams the sidebar lists: where the account has a user or runs the team, and for org
// admins every team of their orgs.
async function visibleTeams() {
  if (!adminTeamsCache) {
    const list = [];
    if (isSys() || me.org_admin_of.length) {
      for (const o of await orgs()) {
        if (orgAdmin(o.id)) list.push(...(await api('GET', `/orgs/${o.id}/teams`).catch(() => [])));
      }
    }
    const seen = new Set(list.map((t) => t.id));
    for (const id of [...me.users.map((u) => u.team_id), ...me.team_admin_of]) {
      if (seen.has(id)) continue;
      seen.add(id);
      const t = await team(id).catch(() => null);
      if (t) list.push(t);
    }
    adminTeamsCache = list.sort((a, b) => a.org_id - b.org_id || a.name.localeCompare(b.name));
  }
  return adminTeamsCache;
}

// ---- router ----------------------------------------------------------------------------

const routes = [
  [/^\/$/, pageHome],
  [/^\/me$/, pageMe],
  [/^\/notifications$/, pageNotifications],
  [/^\/todo$/, pageTodo],
  [/^\/orgs$/, pageOrgs],
  [/^\/orgs\/(\d+)$/, pageOrg],
  [/^\/identities\/(\d+)$/, pageIdentity],
  [/^\/teams\/(\d+)\/users\/(\d+)$/, pageUser],
  [/^\/teams\/(\d+)(?:\/(users|groups|gpus|servers|usage|storages|tokens|import|registrations|settings|audit))?$/, pageTeam],
  [/^\/groups\/(\d+)$/, pageGroup],
  [/^\/drafts\/(\d+)$/, pageDraft],
  [/^\/quotas\/(\d+)$/, pageQuotas],
  [/^\/files$/, pageFilesHome],
  [/^\/files\/(\d+)(?:\/(.*))?$/, pageFiles],
  [/^\/browse$/, pageBrowse],
  [/^\/browse\/(\d+)$/, pageBrowseStorage],
  [/^\/volumes\/(\d+)$/, pageVolume],
  [/^\/storages\/(\d+)$/, pageStorage],
  [/^\/accounts$/, pageAccounts],
  [/^\/templates$/, pageTemplates],
  [/^\/audit$/, pageAudit],
];

let seq = 0;
const app = document.getElementById('app');

function currentPath() {
  return location.hash.replace(/^#/, '').split('?')[0] || '/';
}
/** What follows `?` in the hash, e.g. `#/groups/3?ask=1:5` for a page opened to do something. */
const hashQuery = () => new URLSearchParams(location.hash.split('?')[1] || '');
/** The page stays, without its `?…`: a redraw does not do the same thing again. */
const dropHashQuery = () => history.replaceState(null, '', '#' + currentPath());

/** Draws the current page; `inPlace` (after an action) keeps the old one on screen until the
 *  new one is built, so nothing flashes and the page keeps its height. */
async function render(inPlace = false) {
  const mine = ++seq;
  // Every dialog is modal while it is open; one that is not any more (seen in Chrome on prod; the
  // cause is not known) was left behind by an earlier page and goes.
  for (const d of document.querySelectorAll('dialog')) if (!d.matches(':modal')) d.remove();
  const reg = /^\/register\/(\d+)$/.exec(currentPath());
  if (reg) {
    if (!me) await loadMe().catch(() => null);
    if (mine !== seq) return;
    return renderRegister(Number(reg[1]), mine);
  }
  if (!me) {
    try {
      await loadMe();
      pushSync();
    } catch (e) {
      if (mine !== seq) return;
      if (e.status === 401) return showLogin();
      if (e.outside) return showOutside();
      app.replaceChildren(h('div', { class: 'login-wrap' }, h('div', { class: 'login' }, h('h2', null, tr('無法載入', 'Cannot load')), h('p', null, describe(e)))));
      return;
    }
  }
  const path = currentPath();
  let page = pageNotFound;
  let params = [];
  for (const [re, fn] of routes) {
    const m = re.exec(path);
    if (m) {
      page = fn;
      params = m.slice(1);
      break;
    }
  }
  const main = h('main', { class: 'main' }, h('div', { class: 'loading' }, tr('載入中…', 'Loading…')));
  const side = await sidebar(path);
  if (mine !== seq) return;
  if (!inPlace) app.replaceChildren(h('div', { class: 'shell' }, side, main));
  try {
    const node = await page(...params);
    if (mine !== seq) return;
    main.replaceChildren(node);
  } catch (e) {
    if (mine !== seq) return;
    main.replaceChildren(h('div', { class: 'page' }, h('h1', null, tr('無法顯示這一頁', 'Cannot show this page')), h('div', { class: 'notice warn' }, describe(e))));
  }
  if (inPlace) {
    app.replaceChildren(h('div', { class: 'shell' }, side, main));
    paintBadges();
  }
}

// Redraw the current page in place (after an action), keeping the scroll position.
async function refresh() {
  const y = window.scrollY;
  await render(true);
  window.scrollTo(0, y);
}

window.addEventListener('hashchange', () => {
  render().then(() => window.scrollTo(0, 0));
});

// ---- login -----------------------------------------------------------------------------

// Passkeys (DESIGN §8): WebAuthn takes and gives ArrayBuffers, the API base64url.
const b64u = {
  enc: (buf) => {
    let s = '';
    for (const b of new Uint8Array(buf)) s += String.fromCharCode(b);
    return btoa(s).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
  },
  dec: (s) => Uint8Array.from(atob(s.replace(/-/g, '+').replace(/_/g, '/') + '==='.slice((s.length + 3) % 4)), (c) => c.charCodeAt(0)).buffer,
};
const passkeySupported = () => !!(window.PublicKeyCredential && navigator.credentials && navigator.credentials.get);
/** Why a passkey did not work, in words: cancelled, timed out, or the browser's reason. */
function passkeyError(e) {
  if (e && e.name === 'NotAllowedError') return tr('已取消、逾時，或這個裝置沒有這裡的 passkey', 'Cancelled, timed out, or no passkey for here on this device');
  if (e && e.name === 'InvalidStateError') return tr('這個裝置已經有這個帳號的 passkey', 'This device has a passkey of this account already');
  if (e && e.name === 'SecurityError') return tr('這個網址不能使用 passkey', 'Passkeys do not work at this address');
  return describe(e);
}
let passkeyWait = null;

/** Signs in with a passkey: picked from a list (the button) or from the account field's
 *  suggestions (`conditional`, where the browser offers it). True once signed in. */
async function passkeyLogin(o, conditional) {
  if (passkeyWait) passkeyWait.abort();
  const ctl = new AbortController();
  passkeyWait = ctl;
  const request = { publicKey: { challenge: b64u.dec(o.challenge), rpId: o.rp_id, timeout: o.timeout, userVerification: 'required' }, signal: ctl.signal };
  if (conditional) request.mediation = 'conditional';
  const cred = await navigator.credentials.get(request);
  if (!cred) return false;
  const r = cred.response;
  await api('POST', '/auth/passkey/login', { id: b64u.enc(cred.rawId), client_data_json: b64u.enc(r.clientDataJSON),
    authenticator_data: b64u.enc(r.authenticatorData), signature: b64u.enc(r.signature), user_handle: r.userHandle ? b64u.enc(r.userHandle) : '' });
  return true;
}

function showLogin() {
  const fields = [
    { name: 'login', label: tr('帳號', 'Account'), autocomplete: 'username webauthn', required: true },
    { name: 'password', label: tr('密碼', 'Password'), type: 'password', autocomplete: 'current-password', required: true },
  ];
  const form = makeForm({
    fields, submitText: tr('登入', 'Sign in'), columns: 1,
    onSubmit: async (v) => {
      if (!v.login || !v.password) throw new Error(tr('請輸入帳號與密碼', 'Enter your account and password'));
      await api('POST', '/auth/login', { login: v.login, password: v.password });
      if (passkeyWait) passkeyWait.abort();
      await loadMe();
      render();
    },
  });
  // Shown once the portal says passkeys work at this address. A challenge is fetched ahead,
  // so that the click itself asks the browser: Safari takes a passkey request only then.
  const said = h('p', { class: 'muted small passkey-note', hidden: true });
  const signedIn = async () => { await loadMe(); render(); };
  const failed = (e) => {
    said.textContent = e && e.status === 401 ? tr('這個 passkey 不能登入：可能已被移除，請改用密碼', 'This passkey cannot sign in: it may have been removed; use the password') : passkeyError(e);
    said.hidden = false;
  };
  let fresh = null;
  const prefetch = async () => {
    try { fresh = { o: await api('POST', '/auth/passkey/options', {}), at: Date.now() }; } catch { fresh = null; }
    return fresh;
  };
  const button = h('button', { class: 'passkey-btn', type: 'button', hidden: true, onclick: async () => {
    said.hidden = true;
    button.disabled = true;
    try {
      const f = fresh && Date.now() - fresh.at < 240000 ? fresh : await prefetch();
      fresh = null;
      if (!f) throw new Error(tr('現在不能用 passkey 登入，請稍後再試', 'Signing in with a passkey does not work right now; try again later'));
      if (await passkeyLogin(f.o, false)) await signedIn();
    } catch (e) {
      failed(e);
    } finally {
      button.disabled = false;
      prefetch();
    }
  } }, tr('用 passkey 登入', 'Sign in with a passkey'));
  app.replaceChildren(h('div', { class: 'login-wrap' },
    h('div', { class: 'login' },
      h('div', { class: 'brand' }, h('span', { class: 'brand-mark' }, 'P'), 'Account Portal'),
      h('p', { class: 'lead' }, tr('用 portal 帳號登入。節點上的帳號與 portal 帳號是同一組密碼。',
        'Sign in with your portal account. Your accounts on the nodes use the same password as the portal account.')),
      form, button, said,
      h('div', { class: 'lang-row' }, langSwitch()))));
  form.elements.login.focus();
  if (!passkeySupported()) return;
  (async () => {
    if (!await prefetch()) return; // none here
    const o = fresh.o;
    if (!o.origins.includes(location.origin)) {
      said.replaceChildren(tr('passkey 請從 ', 'For a passkey, open '), h('a', { href: o.origins[0] }, o.origins[0]), tr(' 登入。', '.'));
      said.hidden = false;
      return;
    }
    button.hidden = false;
    // The account field offers passkeys too, where the browser can; with a challenge of its own.
    if (!(PublicKeyCredential.isConditionalMediationAvailable && await PublicKeyCredential.isConditionalMediationAvailable())) return;
    try {
      const c = await api('POST', '/auth/passkey/options', {});
      if (await passkeyLogin(c, true)) await signedIn();
    } catch (e) {
      // Unasked, it says nothing unless a passkey was picked and the portal refused it.
      if (e instanceof ApiError) failed(e);
    }
  })();
}

// From outside the trusted networks only a team's registration form is open (DESIGN §8).
function showOutside() {
  app.replaceChildren(h('div', { class: 'login-wrap' },
    h('div', { class: 'login' },
      h('div', { class: 'brand' }, h('span', { class: 'brand-mark' }, 'P'), 'Account Portal'),
      h('h2', null, tr('請從內網登入', 'Sign in from the internal network')),
      h('p', { class: 'lead' }, tr('你現在從外部網路連線。portal 只能從實驗室的內部網路登入；外部網路只開放註冊表單，連結請向管理者索取。',
        'You are connecting from outside. The portal can only be signed in to from the lab\'s internal network; from outside only the registration form is open. Ask an administrator for its link.')),
      h('div', { class: 'lang-row' }, langSwitch()))));
}

// ---- shell -----------------------------------------------------------------------------

// ---- notifications and to do (DESIGN §2.10) ----------------------------------------------

/** Whether the asker decides on anything: registrations or project groups, in some team. */
const mayDecide = () => isSys() || me.org_admin_of.length > 0 || me.team_admin_of.length > 0 || (me.identity_admin_of || []).length > 0
  || Object.values(me.team_perms || {}).some((ps) => ps.includes('registrations.decide') || ps.includes('groups.approve') || ps.includes('gpus.approve'));
/** The sidebar's two numbers, asked for on every page and once a minute. */
const badgeCounts = { unread: 0, todo: 0 };
let badgeTimer = null;
function paintBadges() {
  for (const el of document.querySelectorAll('[data-badge]')) {
    const n = badgeCounts[el.dataset.badge] || 0;
    el.textContent = n > 99 ? '99+' : String(n);
    el.hidden = n === 0;
  }
  for (const el of document.querySelectorAll('[data-todo-link]')) el.hidden = !mayDecide() && !badgeCounts.todo;
}
async function refreshBadges() {
  try {
    Object.assign(badgeCounts, await api('GET', '/me/badges'));
  } catch { return; }
  paintBadges();
  clearTimeout(badgeTimer);
  badgeTimer = setTimeout(refreshBadges, 60000);
}
function badgeItem(p, label, key) {
  const count = h('span', { class: 'count', 'data-badge': key, hidden: !badgeCounts[key] }, String(badgeCounts[key] || ''));
  const path = location.hash.slice(1) || '/';
  return h('a', { href: '#' + p, class: path === p ? 'active' : null }, h('span', null, label), count);
}

const gib = (b) => `${Math.round((b / 1024 ** 3) * 10) / 10} GB`;
/** What a notification says, in the reader's language. */
function noticeText(n) { return noticeTextFor(LANG, n); }
const noticeTone = (n) => (/rejected|failed|removed|ended|declined/.test(n.kind) ? 'danger' : /ending/.test(n.kind) ? 'warn' : /approved|done|added|accepted/.test(n.kind) ? 'ok' : '');

// ---- browser notifications (Web Push, DESIGN §2.10) --------------------------------------
// The browser's maker runs the push service: a notification reaches the browser wherever it is,
// inside the network or out, and a click opens the portal at its public address.

const pushSupported = () => window.isSecureContext && 'serviceWorker' in navigator && 'PushManager' in window && 'Notification' in window;
const fromB64url = (s) => Uint8Array.from(atob(s.replace(/-/g, '+').replace(/_/g, '/') + '==='.slice((s.length + 3) % 4)), (c) => c.charCodeAt(0));
const toB64url = (buf) => btoa(String.fromCharCode(...new Uint8Array(buf))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');

async function pushSubscription() {
  if (!pushSupported()) return null;
  const reg = await navigator.serviceWorker.getRegistration('/');
  return reg ? reg.pushManager.getSubscription() : null;
}

/** Tells the server about this browser: its keys, the language, where the page is. */
async function pushSave(sub) {
  const j = sub.toJSON();
  await api('PUT', '/me/push', { endpoint: j.endpoint, keys: { p256dh: j.keys.p256dh, auth: j.keys.auth }, lang: LANG, origin: location.origin });
}

async function pushOn() {
  if (!pushSupported()) throw new Error(tr('這個瀏覽器不能顯示通知（用 IP 位址連線時也不行；iPhone 要先把網站加到主畫面）', 'This browser cannot show notifications (nor over an IP address; on an iPhone, add the site to the home screen first)'));
  if (await Notification.requestPermission() !== 'granted') {
    throw new Error(tr('瀏覽器沒有允許通知：請在網址列旁的網站設定裡允許', 'The browser did not allow notifications: allow them in the site settings next to the address bar'));
  }
  const reg = await navigator.serviceWorker.register('/sw.js');
  await navigator.serviceWorker.ready;
  const { key } = await api('GET', '/push/key');
  let sub = await reg.pushManager.getSubscription();
  // Made for another key (the server's was made anew): start over.
  if (sub && sub.options.applicationServerKey && toB64url(sub.options.applicationServerKey) !== key) {
    await sub.unsubscribe();
    sub = null;
  }
  if (!sub) sub = await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: fromB64url(key) });
  await pushSave(sub);
}

async function pushOff() {
  const sub = await pushSubscription();
  if (!sub) return;
  await api('DELETE', '/me/push', { endpoint: sub.endpoint }).catch(() => null);
  await sub.unsubscribe();
}

/** On every start: a browser that shows notifications tells the server again. */
async function pushSync() {
  try {
    const sub = await pushSubscription();
    if (sub && Notification.permission === 'granted') await pushSave(sub);
  } catch { /* next time */ }
}

async function pageNotifications() {
  const box = h('div', { class: 'stack' });
  let items = [];
  let more = true;
  const open = async (n) => {
    if (!n.read) await api('POST', '/me/notifications/read', { ids: [n.id] }).catch(() => null);
    refreshBadges();
    go(n.link || '/');
  };
  const draw = () => {
    box.replaceChildren(items.length
      ? h('div', { class: 'notices' }, items.map((n) => h('a', { href: '#' + (n.link || '/'), class: 'notice-row' + (n.read ? '' : ' unread'),
        onclick: (e) => { e.preventDefault(); open(n); } },
        h('span', { class: 'dot ' + noticeTone(n) }),
        h('span', { class: 'notice-text' }, noticeText(n)),
        h('span', { class: 'muted small nowrap' }, fmtTime(n.created_at)))))
      : h('p', { class: 'muted' }, tr('還沒有通知。', 'No notifications yet.')),
    ...(more && items.length ? [h('button', { type: 'button', onclick: load }, tr('更早的', 'Older'))] : []));
  };
  async function load() {
    const before = items.length ? `&before=${items[items.length - 1].id}` : '';
    const r = await api('GET', `/me/notifications?limit=50${before}`);
    items = items.concat(r.items);
    more = r.items.length === 50;
    draw();
  }
  await load();
  const readAll = h('button', { type: 'button', onclick: () => act(async () => {
    await api('POST', '/me/notifications/read', {});
    items = items.map((n) => ({ ...n, read: true }));
    draw();
    refreshBadges();
  }, tr('全部標為已讀', 'All marked read')) }, tr('全部標為已讀', 'Mark all read'));
  const pushButton = h('button', { type: 'button' });
  const pushNote = h('p', { class: 'muted small' });
  const drawPush = async () => {
    const sub = await pushSubscription().catch(() => null);
    pushButton.disabled = !pushSupported();
    pushButton.textContent = sub ? tr('關閉瀏覽器通知', 'Turn off browser notifications') : tr('開啟瀏覽器通知', 'Turn on browser notifications');
    pushButton.onclick = () => act(async () => { if (sub) await pushOff(); else await pushOn(); await drawPush(); },
      sub ? tr('已關閉這個瀏覽器的通知', 'Notifications are off in this browser') : tr('已開啟：新的通知會出現在這台裝置上', 'On: new notifications show up on this device'));
    pushNote.textContent = !pushSupported()
      ? tr('這個瀏覽器不能顯示通知：用 IP 位址連線時不行；iPhone 要先把網站加到主畫面。', 'This browser cannot show notifications: not over an IP address; on an iPhone, add the site to the home screen first.')
      : sub ? tr('這個瀏覽器會跳出新的通知，沒開著 portal、在外網也收得到。', 'This browser pops up new notifications, also with the portal closed and outside the network.')
        : tr('開啟後，新的通知會跳出在這台裝置上，沒開著 portal、在外網也收得到。每個瀏覽器分別開啟。', 'Once on, new notifications pop up on this device, also with the portal closed and outside the network. Each browser is turned on by itself.');
  };
  await drawPush();
  return h('div', { class: 'page' },
    pageHead(tr('通知', 'Notifications'), { actions: [pushButton, readAll] }),
    pushNote,
    box);
}

/** Saying yes to a project group (DESIGN §2.4): the containers restart to take its gid. */
function acceptInvitation(groupId, label) {
  confirmAction({
    title: tr(`加入「${label}」？`, `Join "${label}"?`), confirmText: tr('接受並加入', 'Accept and join'),
    message: tr('加入後，你在各伺服器上運行中的個人容器會在 5 分鐘後重啟，才拿得到這個群組的權限；請先存檔。沒有運行中的容器就沒有影響。',
      'Once you join, your running personal containers on the servers restart in 5 minutes to get this group\'s access; save your work first. Nothing happens to containers that are not running.'),
    onConfirm: () => act(async () => { await api('POST', `/me/invitations/${groupId}/accept`, {}); refreshBadges(); go(`/groups/${groupId}`); },
      tr(`已加入「${label}」`, `Joined "${label}"`)),
  });
}
const declineInvitation = (groupId, label) => act(async () => { await api('POST', `/me/invitations/${groupId}/decline`, {}); refreshBadges(); go('/todo'); },
  tr(`已拒絕「${label}」的邀請`, `Declined "${label}"`));

async function pageTodo() {
  const { items } = await api('GET', '/me/todo');
  refreshBadges();
  const invites = items.filter((x) => x.kind === 'invitation');
  const regs = items.filter((x) => x.kind === 'registration');
  const groups = items.filter((x) => x.kind === 'group');
  const idents = items.filter((x) => x.kind === 'identity');
  const gpus = items.filter((x) => x.kind === 'gpu');
  const asDraft = (x) => ({ id: x.id, name: x.detail.name, display_name: x.name, description: x.detail.description, quota: x.detail.quota });
  return h('div', { class: 'page' },
    pageHead(tr('待辦', 'To do')),
    items.length ? null : h('p', { class: 'muted' }, tr('沒有等你決定的事。', 'Nothing waits for you.')),
    invites.length ? panel(tr('專案群組的邀請', 'Invitations to project groups'), { flush: true, sub: tr('接受才會加入；加入後運行中的容器會重啟', 'You join only if you accept; running containers restart once you join') },
      table(['Team', tr('專案群組', 'Project group'), tr('邀請人', 'Invited by'), tr('時間', 'When'), ''],
        invites.map((x) => h('tr', null,
          h('td', null, x.team),
          h('td', null, link(x.link, x.name), h('div', { class: 'muted small' }, mono(x.detail.group)),
            x.detail.description ? h('div', { class: 'muted small pre-wrap' }, x.detail.description) : null),
          h('td', null, x.by || '—'),
          h('td', null, fmtTime(x.at)),
          h('td', { class: 'actions' },
            h('button', { class: 'small primary', type: 'button', onclick: () => acceptInvitation(x.id, x.name) }, tr('接受', 'Accept')),
            h('button', { class: 'small', type: 'button', onclick: () => declineInvitation(x.id, x.name) }, tr('拒絕', 'Decline'))))))) : null,
    groups.length ? panel(tr('等待審核的專案群組', 'Project groups waiting for approval'), { flush: true },
      table(['Team', tr('專案群組', 'Project group'), tr('申請人', 'Asked by'), tr('用途說明', 'What it is for'), { label: tr('容量上限', 'Quota'), class: 'num' }, ''],
        groups.map((x) => h('tr', null,
          h('td', null, x.team),
          h('td', null, link(`/drafts/${x.id}`, x.name), h('div', { class: 'muted small' }, mono(x.detail.name),
            x.detail.volumes ? tr(` · ${x.detail.volumes} 個存放區`, ` · ${x.detail.volumes} volumes`) : null)),
          h('td', null, x.by || '—'),
          h('td', { class: 'pre-wrap' }, x.detail.description || h('span', { class: 'faint' }, tr('（沒有填）', '(none given)'))),
          h('td', { class: 'num' }, quotaText(x.detail.quota)),
          h('td', { class: 'actions' },
            link(`/drafts/${x.id}`, tr('查看', 'Open')),
            h('button', { class: 'small primary', type: 'button', onclick: () => approveDialog(asDraft(x)) }, tr('同意', 'Approve')),
            h('button', { class: 'small danger', type: 'button', onclick: () => rejectDialog(asDraft(x)) }, tr('退回', 'Send back'))))))) : null,
    regs.length ? panel(tr('註冊申請', 'Registrations'), { flush: true, sub: tr('在 team 的「註冊審核」分頁決定：那裡可以改帳號名稱與 uid', 'Decide on the team\'s Registrations tab, where the username and uid can be changed') },
      table(['Team', 'Username', tr('姓名', 'Name'), tr('送出時間', 'Submitted'), ''],
        regs.map((x) => rowLink(x.link,
          h('td', null, x.team), h('td', null, mono(x.name)), h('td', null, x.detail.full_name || '—'),
          h('td', null, fmtTime(x.at)), h('td', { class: 'actions' }, link(x.link, tr('去審核', 'Review'))))))) : null,
    idents.length ? panel(tr('身分申請', 'Identity requests'), { flush: true },
      table([tr('身分', 'Identity'), tr('申請人', 'Asked by'), tr('備註', 'Note'), tr('送出時間', 'Submitted'), ''],
        idents.map((x) => h('tr', null,
          h('td', null, link(x.link, identName(x.detail.identity))),
          h('td', null, mono(x.by), x.detail.display_name ? h('div', { class: 'muted small' }, x.detail.display_name) : null,
            x.detail.registration ? h('div', { class: 'muted small' }, tr('隨註冊申請送出', 'sent with a registration')) : null),
          h('td', { class: 'pre-wrap' }, x.detail.note || '—'),
          h('td', null, fmtTime(x.at)),
          h('td', { class: 'actions' }, ...identityDecisions(x.id)))))) : null,
    gpus.length ? panel(tr('伺服器與 GPU 的計畫', 'Plans for servers and GPUs'), { flush: true, sub: tr('有重疊的會列出來：核准就是讓它們一起用。變更核准後取代原本的計畫', 'Overlaps are listed: approving lets them share. An approved change takes the plan\'s place') },
      table(['Team', tr('給誰', 'For'), tr('伺服器與 GPU', 'Servers and GPUs'), tr('時段', 'Time'), tr('用途', 'Purpose'), ''],
        gpus.map((x) => h('tr', null,
          h('td', null, x.team),
          h('td', null, holderHref(x.detail.holder, x.team_id) ? h('a', { href: holderHref(x.detail.holder, x.team_id) }, holderName(x.detail.holder)) : holderName(x.detail.holder),
            h('div', { class: 'muted small' }, x.by || '')),
          h('td', null, x.detail.change_of ? [badge(tr('變更', 'change'), 'warn'), ' '] : null, planWhere(x.detail), overlapNote(x.detail.overlaps),
            x.detail.plan ? h('div', { class: 'muted small' }, tr(`現在：${planWhere(x.detail.plan)}`, `now: ${planWhere(x.detail.plan)}`)) : null),
          h('td', null, gpuWhen(x.detail), x.detail.plan ? h('div', { class: 'muted small' }, tr(`現在：${gpuWhen(x.detail.plan)}`, `now: ${gpuWhen(x.detail.plan)}`)) : null),
          h('td', { class: 'pre-wrap' }, x.detail.purpose || '—'),
          h('td', { class: 'actions' }, ...gpuDecisions(x.id)))))) : null);
}

async function sidebar(path) {
  const active = (p, exact) => (exact ? path === p : path === p || path.startsWith(p + '/'));
  refreshBadges();
  const item = (p, label, hint, exact = false) =>
    h('a', { href: '#' + p, class: active(p, exact) ? 'active' : null }, h('span', null, label), hint ? h('span', { class: 'hint' }, hint) : null);

  // Each team with its project groups and its usage below it: for every team when there are
  // few, otherwise for the one that is open.
  const teams = await visibleTeams();
  const teamLinks = teams.flatMap((t) => {
    const base = `/teams/${t.id}`;
    const subs = [[`${base}/groups`, tr('專案群組', 'Project groups')], [`${base}/gpus`, tr('伺服器與 GPU', 'Servers & GPUs')], [`${base}/usage`, tr('用量與 Quota', 'Usage & quotas')]];
    const inTeam = path === base || path.startsWith(base + '/');
    const onSub = subs.some(([p]) => p === path || path.startsWith(p + '/'));
    const head = h('a', { href: '#' + base, class: inTeam && !onSub ? 'active' : null },
      h('span', null, t.name), teamAdmin(t) ? h('span', { class: 'hint' }, tr('管理', 'manage')) : null);
    if (teams.length > 3 && !inTeam) return [head];
    return [head, ...subs.map(([p, label]) => h('a', { href: '#' + p, class: 'sub' + (path === p || path.startsWith(p + '/') ? ' active' : '') }, h('span', null, label)))];
  });

  const admin = [];
  if (isSys() || me.org_admin_of.length) admin.push(item('/orgs', tr('組織與 team', 'Organizations & teams')));
  if (isSys()) admin.push(item('/accounts', tr('portal 帳號', 'Portal accounts')));
  if (isSys() || me.org_admin_of.length) admin.push(item('/templates', tr('存放區模板', 'Volume templates')));
  if (anyAdmin()) admin.push(item('/audit', tr('稽核紀錄', 'Audit log')));

  const side = h('aside', { class: 'side' });
  const toggle = h('button', { class: 'ghost menu-toggle', type: 'button', onclick: () => side.classList.toggle('open') }, tr('選單', 'Menu'));
  add(side, [
    h('div', { class: 'side-top' },
      h('div', { class: 'brand' }, h('span', { class: 'brand-mark' }, 'P'), 'Account Portal'), toggle),
    h('div', { class: 'nav-wrap' },
      h('nav', { class: 'nav nav-group' }, h('div', { class: 'nav-label' }, tr('我的', 'Mine')),
        item('/', tr('總覽', 'Overview'), null, true),
        h('a', { href: '#/browse', class: path === '/browse' || path.startsWith('/browse/') || path.startsWith('/volumes/') ? 'active' : null }, h('span', null, tr('存放區', 'Volumes'))),
        item('/files', tr('檔案', 'Files')),
        badgeItem('/notifications', tr('通知', 'Notifications'), 'unread'),
        // Those who decide, and anybody asked into a project group (DESIGN §2.4).
        (() => {
          const a = badgeItem('/todo', tr('待辦', 'To do'), 'todo');
          a.dataset.todoLink = '';
          a.hidden = !mayDecide() && !badgeCounts.todo;
          return a;
        })(),
        item('/me', tr('個人設定', 'My settings'))),
      teamLinks.length ? h('nav', { class: 'nav nav-group' }, h('div', { class: 'nav-label' }, 'Team'), teamLinks) : null,
      admin.length ? h('nav', { class: 'nav nav-group' }, h('div', { class: 'nav-label' }, tr('管理', 'Admin')), admin) : null,
      h('div', { class: 'side-foot' },
        h('div', { class: 'who' }, me.account.display_name || me.account.login,
          h('small', null, me.account.login + (isSys() ? ' · system admin' : ''))),
        h('div', { class: 'row' },
          langSwitch(),
          h('button', { class: 'small', type: 'button', onclick: logout }, tr('登出', 'Sign out'))))),
  ]);
  return side;
}

async function logout() {
  try {
    await api('POST', '/auth/logout');
  } catch {
    // The session may already be gone; the cookie is cleared either way.
  }
  me = null;
  location.hash = '#/';
  showLogin();
}

function pageHead(title, { sub, crumbs, actions } = {}) {
  return h('div', { class: 'page-head' },
    h('div', null,
      crumbs ? h('div', { class: 'crumbs' }, crumbs.flatMap((c, i) => [i ? h('span', { class: 'sep' }, '/') : null, c])) : null,
      h('h1', null, title),
      sub ? h('div', { class: 'sub' }, sub) : null),
    actions ? h('div', { class: 'row' }, actions) : null);
}

function panel(title, opts, ...body) {
  const { sub, actions, flush } = opts || {};
  return h('section', { class: 'panel' },
    title ? h('div', { class: 'panel-head' },
      h('div', null, h('h2', null, title), sub ? h('div', { class: 'sub' }, sub) : null),
      actions ? h('div', { class: 'row' }, actions) : null) : null,
    h('div', { class: 'panel-body' + (flush ? ' flush' : '') }, ...body));
}

function table(headers, rows, empty = tr('沒有資料', 'No data')) {
  if (!rows.length) return h('div', { class: 'empty' }, empty);
  return h('div', { class: 'table-wrap' }, h('table', null,
    h('thead', null, h('tr', null, headers.map((x) => (typeof x === 'string' ? h('th', null, x) : h('th', { class: x.class }, x.label))))),
    h('tbody', null, rows)));
}

/** A user locked on the nodes: by its own setting, or because its portal account is disabled. */
function lockBadge(u) {
  if (u.account_disabled) return badge(tr('帳號已停用', 'account disabled'), 'danger');
  return u.locked ? badge(tr('已鎖定', 'locked'), 'danger') : null;
}

function rowLink(path, ...cells) {
  return h('tr', { class: 'link', onclick: (ev) => { if (!ev.target.closest('a, button, input, label, select')) go(path); } }, cells);
}

function pageNotFound() {
  return h('div', { class: 'page' }, pageHead(tr('找不到這一頁', 'Page not found')), h('p', null, link('/', tr('回到總覽', 'Back to overview'))));
}

// ---- 總覽 ------------------------------------------------------------------------------

async function pageHome() {
  const [volumes, quotas, groupsByTeam] = await Promise.all([
    api('GET', '/me/volumes').catch(() => []),
    api('GET', '/me/quotas').catch(() => []),
    Promise.all(me.users.map((u) => api('GET', `/teams/${u.team_id}/groups?mine=1`).then((gs) => [u.team_id, gs]).catch(() => [u.team_id, []]))),
  ]);
  const drafts = (await Promise.all(me.users.map((u) => api('GET', `/teams/${u.team_id}/drafts`)
    .then((ds) => ds.filter((d) => d.owner_user_id === u.id)).catch(() => [])))).flat();
  const teams = new Map(await Promise.all(me.users.map(async (u) => [u.team_id, await team(u.team_id).catch(() => null)])));

  const users = me.users.length
    ? table(['Team', 'Username', 'uid', 'gid', 'Home', 'Shell', tr('狀態', 'Status')], me.users.map((u) => h('tr', null,
        h('td', null, teams.get(u.team_id) ? link(`/teams/${u.team_id}`, teams.get(u.team_id).name) : `#${u.team_id}`),
        h('td', null, mono(u.username)),
        h('td', { class: 'num' }, u.uid), h('td', { class: 'num' }, u.gid),
        h('td', null, mono(u.home || tr('（team 預設）', '(team default)'))), h('td', null, mono(u.shell || tr('（team 預設）', '(team default)'))),
        h('td', null, lockBadge(u) || badge(tr('正常', 'active'), 'ok')))))
    : h('div', { class: 'empty' }, tr('這個 portal 帳號沒有連結任何節點上的 user。', 'This portal account is not linked to any user on the nodes.'));
  const managed = anyAdmin() ? (await visibleTeams()).filter(teamAdmin) : [];

  const role = (g) => {
    if (me.owner_of.includes(g.id)) return g.kind === 'user' ? badge(tr('個人', 'personal'), null) : badge('owner', 'accent');
    if (me.admin_of.includes(g.id)) return badge('admin', 'accent');
    return badge(tr('成員', 'member'));
  };
  const groupRows = [];
  for (const [teamId, gs] of groupsByTeam) {
    groupRows.push(...groupTree(gs.filter((g) => me.owner_of.includes(g.id) || me.admin_of.includes(g.id) || me.member_of.includes(g.id)), {
      title: (g) => [link(`/groups/${g.id}`, groupLabel(g)), g.display_name ? h('div', { class: 'muted small' }, mono(g.name)) : null],
      row: (g, name) => rowLink(`/groups/${g.id}`, name,
        h('td', { class: 'num' }, g.gid),
        h('td', null, teams.get(teamId)?.name ?? ''),
        h('td', null, role(g))),
    }).rows);
  }

  for (const d of drafts) {
    groupRows.unshift(rowLink(`/drafts/${d.id}`,
      h('td', null, link(`/drafts/${d.id}`, groupLabel(d)), h('div', { class: 'muted small' }, mono(d.name))),
      h('td', { class: 'num faint' }, '—'),
      h('td', null, teams.get(d.team_id)?.name ?? ''),
      h('td', null, draftBadge(d), d.status === 'rejected' && d.reason ? h('div', { class: 'muted small' }, tr(`原因：${d.reason}`, `Reason: ${d.reason}`)) : null)));
  }
  const newProject = me.users.length ? [notesButton([...teams.values()]),
    h('button', { class: 'primary', type: 'button', onclick: () => createProject() }, tr('建立專案', 'Create project'))] : null;

  // What a template made below a project is reached through the project: one row each.
  const listedIds = new Set(volumes.map((v) => v.id));
  const volRows = volumes.filter((v) => v.pinned || !listedIds.has(v.parent_id)).map((v) => rowLink(`/volumes/${v.id}`,
    h('td', null, link(`/volumes/${v.id}`, mono(v.path)), v.pinned ? h('span', { class: 'muted', title: tr('已釘選', 'Pinned') }, ' ★') : null),
    h('td', null, v.group_label || '—'),
    h('td', null, badge(ACCESS_BADGE[v.access][0], ACCESS_BADGE[v.access][1])),
    h('td', { class: 'small muted' }, ...whereCell(v.storage, v.path))));

  const orgName = new Map((anyAdmin() ? await orgs().catch(() => []) : []).map((o) => [o.id, o.name]));
  const managedPanel = managed.length ? panel(tr('你管理的 team', 'Teams you manage'), { flush: true },
    table(['Team', tr('組織', 'Organization'), tr('uid 範圍', 'uid ranges'), tr('專案 gid 範圍', 'Project gid ranges')], managed.map((t) => rowLink(`/teams/${t.id}`,
      h('td', null, link(`/teams/${t.id}`, t.name)), h('td', null, orgName.get(t.org_id) ?? ''),
      h('td', null, mono(showRanges(t.uid_ranges) || '—')), h('td', null, mono(showRanges(t.gid_ranges) || '—')))))) : null;
  const regs = (me.registrations || []).filter((r) => r.status !== 'approved');
  const regPanel = regs.length ? panel(tr('我的註冊申請', 'My registrations'), { flush: true },
    table(['Team', 'Username', tr('送出時間', 'Submitted'), tr('狀態', 'Status')], regs.map((r) => h('tr', null,
      h('td', null, r.team), h('td', null, mono(r.username)), h('td', null, fmtTime(r.created_at)),
      h('td', null, r.status === 'rejected' ? h('span', null, badge(REG_STATUS.rejected, 'danger'), r.reason ? ` ${r.reason}` : '') : badge(REG_STATUS[r.status], 'warn')))))) : null;
  return h('div', { class: 'page' },
    pageHead(tr(`你好，${me.account.display_name || me.account.login}`, `Hello, ${me.account.display_name || me.account.login}`),
      {}),
    regPanel,
    managedPanel,
    me.users.length || (!managed.length && !regs.length) ? panel(tr('節點上的 user', 'Users on the nodes'), { flush: true }, users) : null,
    me.users.length ? panel(tr('我的專案群組', 'My project groups'), { flush: true, actions: newProject },
      h('div', { class: 'tree' }, table([tr('專案群組', 'Project group'), 'gid', 'Team', tr('身分', 'Role')], groupRows, tr('還沒有加入任何專案群組。', 'You are not in any project group yet.')))) : null,
    ...quotas.filter((q) => q.rows.length).map((q) => panel(tr('我的用量', 'My usage'), { flush: true,
      sub: h('span', null, mono(`${q.mount.nfs_host}:${q.mount.nfs_path}`), q.mount.quota_mode === 'observe' ? tr(' · 上限還沒有套用到 NAS', ' · limits are not enforced on the NAS yet') : null) },
      table([tr('對象', 'Whose'), tr('用量', 'Used'), tr('上限', 'Limit')], q.rows.map((r) => h('tr', null,
        h('td', null, r.kind === 'user' ? tr(`我（${r.name}）`, `me (${r.name})`) : r.personal ? tr(`我的 user group（${r.name}）`, `my user group (${r.name})`) : tr(`專案 ${r.label}`, `project ${r.label}`)),
        h('td', null, usageBar(r.used, r.limit)),
        h('td', null, limitText(r.limit))))))),
    me.users.length ? panel(tr('我的存放區', 'My volumes'), { flush: true,
      actions: h('a', { class: 'button', href: '#/browse' }, tr('瀏覽全部存放區', 'Browse all volumes')) },
      table([tr('路徑', 'Path'), tr('專案群組', 'Project group'), tr('我的權限', 'My access'), tr('伺服器上的位置', 'On the servers')], volRows,
        tr('還沒有。到「存放區」找一個開放的分類建立，或把常用的釘選到這裡。', 'None yet. Find an open category under Volumes and create one, or pin the ones you use here.'))) : null);
}

/**
 * Starting a project (DESIGN §2.9): a draft of the project group, where its volumes are
 * planned next; then it is created, or submitted where the team reviews new projects.
 */
async function createProject(teamId) {
  const fields = [...GROUP_NAME_FIELDS, quotaField(null), descriptionField()];
  if (!teamId && me.users.length > 1) {
    fields.unshift({ name: 'team', label: 'Team', type: 'select', wide: true,
      options: me.users.map((u) => [u.team_id, teamCache.get(u.team_id)?.name ?? `#${u.team_id}`]) });
  }
  const dlg = formDialog({
    title: tr('建立專案', 'Create project'), fields, submitText: tr('下一步：規劃存放區', 'Next: plan its volumes'), columns: 1,
    onSubmit: async (v) => {
      checkGroupId(v.name);
      const t = Number(v.team || teamId || me.users[0].team_id);
      const d = await api('POST', `/teams/${t}/drafts`, { name: v.name, display_name: v.display_name, visibility: v.visibility,
        description: v.description || '', quota: quotaBytes(v.quota) });
      go(`/drafts/${d.id}`);
    },
  });
  autoId(dlg.querySelector('form'));
}

// ---- 個人設定 ----------------------------------------------------------------------------

async function pageMe() {
  const sections = [];
  sections.push(panel(tr('portal 帳號', 'Portal account'), null,
    h('dl', { class: 'facts' },
      h('dt', null, tr('登入名稱', 'Login')), h('dd', null, mono(me.account.login)),
      h('dt', null, tr('顯示名稱', 'Display name')), h('dd', null, me.account.display_name || '—'),
      h('dt', null, tr('角色', 'Roles')), h('dd', null, h('div', { class: 'chips' },
        isSys() ? badge('system admin', 'accent') : null,
        me.org_admin_of.length ? badge(`org admin ×${me.org_admin_of.length}`, 'accent') : null,
        me.team_admin_of.length ? badge(`team admin ×${me.team_admin_of.length}`, 'accent') : null,
        !anyAdmin() ? badge(tr('一般使用者', 'regular user')) : null)))));
  const idents = await myIdentitiesPanel();
  if (idents) sections.push(idents);
  const passkeys = await passkeysPanel();

  sections.push(panel(tr('變更密碼', 'Change password'), { sub: tr('同時更新 portal 與每個 team 節點上的密碼，並登出其他裝置。',
    'Updates the password for the portal and on every team\'s nodes, and signs out your other devices.') },
    makeForm({
      fields: [
        { name: 'old', label: tr('目前的密碼', 'Current password'), type: 'password', autocomplete: 'current-password', wide: true },
        { name: 'new1', label: tr('新密碼', 'New password'), type: 'password', autocomplete: 'new-password', hint: tr('至少 8 個字元', 'At least 8 characters') },
        { name: 'new2', label: tr('再輸入一次', 'Repeat new password'), type: 'password', autocomplete: 'new-password' },
      ],
      submitText: tr('變更密碼', 'Change password'),
      onSubmit: async (v, form) => {
        if (v.new1 !== v.new2) throw new Error(tr('兩次輸入的新密碼不同', 'The two new passwords differ'));
        await api('PUT', '/me/password', { old_password: v.old, new_password: v.new1 });
        form.reset();
        toast(tr('密碼已變更；節點會在下一次同步後套用', 'Password changed; the nodes apply it at the next sync'));
      },
    })));
  if (passkeys) sections.push(passkeys);

  for (const u of me.users) {
    const t = await team(u.team_id).catch(() => null);
    const q = me.users.length > 1 ? `?user=${u.id}` : '';
    const keys = await api('GET', `/me/ssh-keys${q}`).catch(() => []);
    const label = `${t ? t.name : '#' + u.team_id} · ${u.username}`;
    sections.push(panel(tr(`基本資料：${label}`, `Profile: ${label}`), { sub: `uid ${u.uid} · gid ${u.gid}` },
      makeForm({
        fields: profileFields(u),
        onSubmit: async (v) => {
          const patch = profilePatch(u, v);
          if (!Object.keys(patch).length) return toast(tr('沒有變更', 'No changes'));
          await api('PATCH', `/me${q}`, patch);
          await loadMe();
          toast(tr('已儲存', 'Saved'));
        },
      })));
    sections.push(sshKeysPanel(tr(`SSH 公鑰：${label}`, `SSH public keys: ${label}`), keys, `/me/ssh-keys`, q));
  }
  return h('div', { class: 'page' }, pageHead(tr('個人設定', 'My settings')), ...sections);
}

/** The second step of adding a passkey: the browser makes it on a click, and the portal keeps it. */
function passkeyMake(o, name) {
  const said = h('div', { class: 'form-error', hidden: true });
  let dlg;
  const go = h('button', { class: 'primary', type: 'button', onclick: async () => {
    said.hidden = true;
    go.disabled = true;
    try {
      let cred;
      try {
        cred = await navigator.credentials.create({ publicKey: {
          challenge: b64u.dec(o.challenge), rp: { id: o.rp.id, name: o.rp.name },
          user: { id: b64u.dec(o.user.id), name: o.user.name, displayName: o.user.display_name },
          pubKeyCredParams: o.algorithms.map((alg) => ({ type: 'public-key', alg })),
          excludeCredentials: o.exclude.map((id) => ({ type: 'public-key', id: b64u.dec(id) })),
          authenticatorSelection: { residentKey: 'required', requireResidentKey: true, userVerification: 'required' },
          attestation: 'none', timeout: o.timeout,
        } });
      } catch (e) { throw new Error(passkeyError(e)); }
      const res = cred.response;
      await api('POST', '/me/passkeys', { client_data_json: b64u.enc(res.clientDataJSON), attestation_object: b64u.enc(res.attestationObject),
        transports: res.getTransports ? res.getTransports() : [], name });
      dlg.close();
      toast(tr('已新增 passkey', 'Passkey added'));
      await refresh();
    } catch (e) {
      said.textContent = e instanceof ApiError ? describe(e) : e.message;
      said.hidden = false;
      go.disabled = false;
    }
  } }, tr('建立 passkey', 'Make the passkey'));
  dlg = openDialog(tr('新增 passkey', 'Add a passkey'),
    h('p', null, tr('按下按鈕，照瀏覽器的指示用指紋、臉部辨識、螢幕鎖或安全金鑰建立。5 分鐘內有效。', 'Press the button and follow the browser: a fingerprint, your face, the screen lock or a security key. Good for 5 minutes.')),
    said, h('div', { class: 'row' }, go, h('button', { type: 'button', onclick: () => dlg.close() }, tr('取消', 'Cancel'))));
}

/** A name for a new passkey from where it is made: "Chrome on Windows" and the like. */
function devicePasskeyName() {
  const ua = navigator.userAgent;
  const os = /iPhone/.test(ua) ? 'iPhone' : /iPad/.test(ua) ? 'iPad' : /Android/.test(ua) ? 'Android' : /Mac OS X/.test(ua) ? 'macOS'
    : /Windows/.test(ua) ? 'Windows' : /CrOS/.test(ua) ? 'ChromeOS' : /Linux/.test(ua) ? 'Linux' : '';
  const browser = /Edg\//.test(ua) ? 'Edge' : /Firefox\//.test(ua) ? 'Firefox' : /Chrome\//.test(ua) ? 'Chrome' : /Safari\//.test(ua) ? 'Safari' : '';
  return [browser, os].filter(Boolean).join(tr(' · ', ' on ')) || 'passkey';
}

/** The account's passkeys (DESIGN §8): sign in to the portal without the password. Made only
 *  at the portal's own addresses, giving the password once more. */
async function passkeysPanel() {
  const r = await api('GET', '/me/passkeys').catch(() => null);
  if (!r || !r.enabled) return null;
  const here = r.origins.includes(location.origin);
  const add = h('button', { class: 'primary', type: 'button', disabled: !here || !passkeySupported(), onclick: () => formDialog({
    title: tr('新增 passkey', 'Add a passkey'), columns: 1, submitText: tr('下一步', 'Next'),
    intro: tr('先輸入目前的密碼，接著瀏覽器會請你用指紋、臉部辨識、螢幕鎖或安全金鑰建立 passkey。也可以選「使用手機」，用手機掃 QR code 存在手機上。',
      'Give your current password first; then the browser asks you to make the passkey with a fingerprint, your face, the screen lock or a security key. "Use a phone" keeps it on your phone by scanning a QR code.'),
    fields: [
      { name: 'password', label: tr('目前的密碼', 'Current password'), type: 'password', autocomplete: 'current-password', required: true, wide: true },
      { name: 'name', label: tr('名稱', 'Name'), value: devicePasskeyName(), wide: true, hint: tr('之後認得出是哪一個就好，例如「辦公室電腦」', 'So you know it later, e.g. "office desktop"') },
    ],
    // The password first; then a click of its own asks the browser (Safari takes a passkey
    // request only straight from a click).
    onSubmit: async (v) => {
      let o;
      try {
        o = await api('POST', '/me/passkeys/options', { password: v.password });
      } catch (e) {
        if (e instanceof ApiError && /current password/.test(e.message)) throw new Error(tr('目前的密碼不對', 'The current password is wrong'));
        throw e;
      }
      setTimeout(() => passkeyMake(o, v.name));
    },
  }) }, tr('新增 passkey', 'Add a passkey'));
  const rows = r.passkeys.map((p) => h('tr', null,
    h('td', null, p.name, p.synced ? [' ', badge(tr('已同步', 'synced'), 'ok')] : null),
    h('td', null, fmtTime(p.created_at)),
    h('td', null, p.last_used_at ? fmtTime(p.last_used_at) : h('span', { class: 'faint' }, tr('還沒用過', 'not yet'))),
    h('td', { class: 'actions' },
      h('button', { class: 'small', type: 'button', onclick: () => formDialog({
        title: tr('改名', 'Rename'), columns: 1, submitText: tr('儲存', 'Save'),
        fields: [{ name: 'name', label: tr('名稱', 'Name'), value: p.name, wide: true }],
        onSubmit: (v) => act(() => api('PATCH', `/me/passkeys/${p.id}`, { name: v.name }), tr('已改名', 'Renamed')),
      }) }, tr('改名', 'Rename')), ' ',
      h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
        title: tr(`移除「${p.name}」？`, `Remove "${p.name}"?`), confirmText: tr('移除', 'Remove'),
        message: tr('之後不能再用它登入 portal；裝置上的 passkey 請自己在裝置的密碼管理裡刪掉。', 'It no longer signs in to the portal; delete it from the device\'s password manager yourself.'),
        onConfirm: () => act(() => api('DELETE', `/me/passkeys/${p.id}`), tr('已移除', 'Removed')),
      }) }, tr('移除', 'Remove')))));
  return panel('Passkey', { flush: true, actions: add,
    sub: tr('用手機或電腦的指紋、臉部辨識、螢幕鎖登入 portal，不用輸入密碼。只用來登入 portal；節點的 ssh 仍用密碼或公鑰。',
      'Sign in to the portal with your phone\'s or computer\'s fingerprint, face or screen lock instead of the password. For the portal only; ssh to the nodes still takes the password or a key.') },
    here ? null : h('div', { class: 'notice warn' }, tr('passkey 只能在這些網址新增與使用：', 'Passkeys are added and used at these addresses only: '),
      r.origins.map((o, i) => [i ? '、' : null, h('a', { href: o }, o)])),
    here && !passkeySupported() ? h('div', { class: 'notice warn' }, tr('這個瀏覽器不支援 passkey。', 'This browser does not support passkeys.')) : null,
    table([tr('名稱', 'Name'), tr('建立', 'Made'), tr('最後使用', 'Last used'), ''], rows, tr('還沒有 passkey。', 'No passkeys yet.')));
}

function sshKeysPanel(title, keys, base, query = '') {
  const rows = keys.map((k) => h('tr', null,
    h('td', null, mono(k.key.split(' ')[0])),
    h('td', null, k.comment || h('span', { class: 'faint' }, tr('（無註解）', '(no comment)'))),
    h('td', { class: 'small muted' }, mono(k.key.split(' ')[1]?.slice(-24) ?? '')),
    h('td', { class: 'actions' }, h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
      title: tr('刪除這把公鑰？', 'Delete this public key?'),
      message: tr(`${k.comment || k.key.slice(0, 40)}：節點下一次同步後就不能再用它登入。`, `${k.comment || k.key.slice(0, 40)}: after the next sync of the nodes it can no longer be used to sign in.`),
      confirmText: tr('刪除', 'Delete'),
      onConfirm: () => act(() => api('DELETE', `${base}/${k.id}${query}`), tr('已刪除公鑰', 'Public key deleted')),
    }) }, tr('刪除', 'Delete')))));
  return panel(title, { flush: true, sub: tr('寫進節點上的 authorized_keys', 'Written to authorized_keys on the nodes'), actions: h('button', { type: 'button', onclick: () => formDialog({
    title: tr('加入 SSH 公鑰', 'Add SSH public key'), columns: 1,
    fields: [{ name: 'key', label: tr('公鑰', 'Public key'), type: 'textarea', rows: 5, placeholder: 'ssh-ed25519 AAAA… you@laptop',
      hint: tr('貼上一整行 .pub 檔內容；不接受 command= 之類的選項', 'Paste the whole line of the .pub file; options such as command= are not accepted') }],
    submitText: tr('加入', 'Add'),
    onSubmit: (v) => act(() => api('POST', `${base}${query}`, { key: v.key }), tr('已加入公鑰', 'Public key added')),
  }) }, tr('加入公鑰', 'Add key')) },
  table([tr('類型', 'Type'), tr('註解', 'Comment'), tr('指紋（尾段）', 'Fingerprint (tail)'), ''], rows, tr('還沒有公鑰。', 'No public keys yet.')));
}

// ---- 組織 ------------------------------------------------------------------------------

async function pageOrgs() {
  const list = await orgs();
  const rows = list.map((o) => rowLink(`/orgs/${o.id}`, h('td', null, link(`/orgs/${o.id}`, o.name)),
    h('td', null, orgAdmin(o.id) ? badge(tr('可管理', 'manage'), 'accent') : badge(tr('檢視', 'view')))));
  const create = isSys() ? h('button', { class: 'primary', type: 'button', onclick: () => formDialog({
    title: tr('建立組織', 'Create organization'), columns: 1,
    fields: [{ name: 'name', label: tr('名稱', 'Name'), required: true, hint: tr('英數、.、_、-，以英數開頭', 'Letters, digits, ., _ and -, starting with a letter or digit') }],
    submitText: tr('建立', 'Create'),
    onSubmit: async (v) => {
      const o = await api('POST', '/orgs', { name: v.name });
      orgCache = null;
      go(`/orgs/${o.id}`);
    },
  }) }, tr('建立組織', 'Create organization')) : null;
  return h('div', { class: 'page' },
    pageHead(tr('組織與 team', 'Organizations & teams'), { sub: tr('組織分配 uid / gid 範圍給 team；team 裡管理 user 與專案群組。',
      'Organizations hand out uid / gid ranges to teams; a team manages users and project groups.'), actions: create }),
    panel(null, { flush: true }, table([tr('組織', 'Organization'), tr('你的權限', 'Your access')], rows, tr('沒有可見的組織。', 'No organizations visible.'))));
}

async function pageOrg(id) {
  id = Number(id);
  const list = await orgs();
  const org = list.find((o) => o.id === id);
  if (!org) throw new ApiError(404, `org ${id}`);
  const [teams, admins] = await Promise.all([
    api('GET', `/orgs/${id}/teams`),
    orgAdmin(id) ? api('GET', `/orgs/${id}/admins`).catch(() => []) : Promise.resolve([]),
  ]);
  const teamRows = teams.map((t) => rowLink(`/teams/${t.id}`,
    h('td', null, link(`/teams/${t.id}`, t.name)),
    h('td', null, REG_MODE[t.registration_mode] ?? t.registration_mode),
    h('td', { class: 'num' }, t.max_owned_groups),
    h('td', { class: 'num' }, t.max_groups_per_user ?? tr('不限', 'no limit')),
    h('td', { class: 'num faint' }, t.serial)));

  const createTeam = orgAdmin(id) ? h('button', { class: 'primary', type: 'button', onclick: () => formDialog({
    title: tr('建立 team', 'Create team'),
    intro: tr('user 的 uid 與他的 user group 共用 uid 範圍；專案群組的 gid 從 gid 範圍配。兩個範圍不能重疊，下限 1000。',
      'A user\'s uid and their user group share the uid range; project group gids come from the gid range. The ranges may not overlap; the minimum is 1000.'),
    fields: [
      { name: 'name', label: tr('名稱', 'Name'), required: true, wide: true, hint: tr('英數、.、_、-，以英數開頭', 'Letters, digits, ., _ and -, starting with a letter or digit') },
      { name: 'uid', label: tr('uid 範圍', 'uid ranges'), placeholder: '60000-60999', required: true },
      { name: 'gid', label: tr('專案群組的 gid 範圍', 'gid ranges for project groups'), placeholder: '65000-65999', hint: tr('留空就不能建專案群組，之後可補', 'Leave empty and no project groups can be created; can be added later') },
    ],
    submitText: tr('建立', 'Create'),
    onSubmit: async (v) => {
      const body = { name: v.name, uid_ranges: parseRanges(v.uid) };
      if (v.gid) body.gid_ranges = parseRanges(v.gid);
      const t = await api('POST', `/orgs/${id}/teams`, body);
      await loadMe();
      go(`/teams/${t.id}/settings`);
    },
  }) }, tr('建立 team', 'Create team')) : null;

  const out = [pageHead(org.name, { crumbs: [link('/orgs', tr('組織', 'Organizations'))], actions: createTeam }),
    panel('Team', { flush: true }, table(['Team', tr('自助註冊', 'Self-registration'), tr('每人可擁有專案群組', 'Project groups each may own'),
      tr('每人可加入專案群組', 'Project groups each may join'), 'serial'], teamRows, tr('還沒有 team。', 'No teams yet.')))];

  const idents = await identitiesPanel(id);
  if (idents) out.push(idents);
  if (orgAdmin(id)) {
    out.push(panel('org admin', { sub: tr('可以建立 team、設定 uid / gid 範圍、登記 storage。', 'Can create teams, set uid / gid ranges and register storages.') },
      loginChips(admins.map((a) => a.login), isSys(), (logins) => api('PUT', `/orgs/${id}/admins`, { accounts: logins }))));
  }
  if (isSys()) {
    out.push(panel(tr('組織設定', 'Organization settings'), null,
      makeForm({
        fields: [{ name: 'name', label: tr('名稱', 'Name'), value: org.name, wide: true }],
        onSubmit: async (v) => {
          await api('PATCH', `/orgs/${id}`, { name: v.name });
          orgCache = null;
          await refresh();
          toast(tr('已改名', 'Renamed'));
        },
      }),
      h('div', { class: 'spread' }, h('span', { class: 'muted' }, tr('組織底下沒有 team 時才能刪除。', 'An organization can only be deleted when it has no teams.')),
        h('button', { class: 'danger', type: 'button', onclick: () => confirmAction({
          title: tr(`刪除組織 ${org.name}？`, `Delete organization ${org.name}?`), message: tr('這個動作不能復原。', 'This cannot be undone.'),
          confirmText: tr('刪除', 'Delete'), typed: org.name,
          onConfirm: async () => {
            await api('DELETE', `/orgs/${id}`);
            orgCache = null;
            toast(tr('已刪除組織', 'Organization deleted'));
            go('/orgs');
          },
        }) }, tr('刪除組織', 'Delete organization')))));
  }
  return h('div', { class: 'page' }, ...out);
}

// A list of account logins edited as chips; `save(list)` replaces the whole list.
function loginChips(logins, editable, save) {
  const wrap = h('div', { class: 'stack' });
  const chips = h('div', { class: 'chips' }, logins.length ? logins.map((l) => h('span', { class: 'chip' + (editable ? '' : ' static') }, l,
    editable ? h('button', { type: 'button', title: tr('移除', 'Remove'), onclick: () => act(() => save(logins.filter((x) => x !== l)), tr(`已移除 ${l}`, `Removed ${l}`)) }, '×') : null))
    : h('span', { class: 'muted' }, tr('（沒有人）', '(nobody)')));
  wrap.append(chips);
  if (editable) {
    wrap.append(inlineAdd({ placeholder: tr('portal 帳號的 login', 'portal account login'), label: tr('加入 portal 帳號', 'Add portal account'),
      onAdd: (login) => act(() => save([...logins, login]), tr(`已加入 ${login}`, `Added ${login}`)) }));
  }
  return wrap;
}

// ---- Markdown (team notes) ---------------------------------------------------------------
// A small, safe subset: headings, paragraphs, lists (nested by indenting), numbered lists,
// quotes, code blocks and rules; inline code, bold, italics and links. Text only ever becomes
// text nodes, and links lead to http(s), mailto or a page of the portal.

function mdInline(text) {
  const out = [];
  const re = /(`[^`]+`)|(\*\*[^*]+\*\*)|(\*[^*\s][^*]*\*)|(\[[^\]]+\]\([^)\s]+\))/g;
  let last = 0;
  let m;
  while ((m = re.exec(text))) {
    if (m.index > last) out.push(text.slice(last, m.index));
    const t = m[0];
    if (m[1]) out.push(h('code', null, t.slice(1, -1)));
    else if (m[2]) out.push(h('strong', null, mdInline(t.slice(2, -2))));
    else if (m[3]) out.push(h('em', null, mdInline(t.slice(1, -1))));
    else {
      const [, label, href] = /^\[([^\]]+)\]\(([^)\s]+)\)$/.exec(t);
      const inside = href.startsWith('#/');
      out.push(/^(https?:\/\/|mailto:|#\/)/i.test(href)
        ? h('a', { href, target: inside ? null : '_blank', rel: inside ? null : 'noopener' }, mdInline(label)) : label);
    }
    last = m.index + t.length;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}

const MD_ITEM = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/;
const mdIndent = (line) => line.match(/^\s*/)[0].replace(/\t/g, '    ').length;

/** A list starting at `lines[start]`, with the lists indented below its items; [node, next line]. */
function mdList(lines, start) {
  const base = mdIndent(lines[start]);
  const list = h(/^\s*\d/.test(lines[start]) ? 'ol' : 'ul');
  let item = null;
  let i = start;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      let j = i + 1;
      while (j < lines.length && !lines[j].trim()) j += 1;
      if (j < lines.length && MD_ITEM.test(lines[j]) && mdIndent(lines[j]) >= base) { i = j; continue; }
      break;
    }
    const m = MD_ITEM.exec(line);
    const at = mdIndent(line);
    if (m && at === base) {
      item = h('li', null, mdInline(m[3]));
      list.append(item);
      i += 1;
    } else if (m && at > base && item) {
      const [sub, next] = mdList(lines, i);
      item.append(sub);
      i = next;
    } else if (!m && at > base && item) {
      item.append(h('br'), ...mdInline(line.trim()));
      i += 1;
    } else break;
  }
  return [list, i];
}

function renderMarkdown(src) {
  const lines = String(src || '').replace(/\r\n?/g, '\n').split('\n');
  const root = h('div', { class: 'md' });
  const opens = (l) => /^```|^#{1,6}\s|^>|^\s*(---|\*\*\*|___)\s*$/.test(l) || MD_ITEM.test(l);
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    let m;
    if (!line.trim()) {
      i += 1;
    } else if (/^```/.test(line)) {
      const code = [];
      i += 1;
      while (i < lines.length && !/^```/.test(lines[i])) { code.push(lines[i]); i += 1; }
      i += 1;
      root.append(h('pre', null, h('code', null, code.join('\n'))));
    } else if ((m = /^(#{1,6})\s+(.*)$/.exec(line))) {
      root.append(h(`h${Math.min(6, m[1].length + 2)}`, null, mdInline(m[2])));
      i += 1;
    } else if (/^\s*(---|\*\*\*|___)\s*$/.test(line)) {
      root.append(h('hr'));
      i += 1;
    } else if (/^>/.test(line)) {
      const quoted = [];
      while (i < lines.length && /^>/.test(lines[i])) { quoted.push(lines[i].replace(/^>\s?/, '')); i += 1; }
      root.append(h('blockquote', null, ...renderMarkdown(quoted.join('\n')).childNodes));
    } else if (MD_ITEM.test(line)) {
      const [list, next] = mdList(lines, i);
      root.append(list);
      i = next;
    } else {
      const para = [];
      while (i < lines.length && lines[i].trim() && (!para.length || !opens(lines[i]))) { para.push(lines[i].trim()); i += 1; }
      root.append(h('p', null, para.flatMap((l, k) => (k ? [h('br'), ...mdInline(l)] : mdInline(l)))));
    }
  }
  return root;
}

// What a team tells its people about projects (DESIGN §2.9), in the reader's language when
// it is written in it, otherwise in the other one.
const notesOf = (t) => {
  const n = (t && t.project_notes) || {};
  return n[LANG] || n[LANG === 'en' ? 'zh' : 'en'] || '';
};
function notesDialog(teams) {
  const parts = teams.map((t) => h('div', { class: 'stack' },
    teams.length > 1 ? h('h3', null, t.name) : null,
    notesOf(t) ? renderMarkdown(notesOf(t)) : h('p', { class: 'muted' }, tr('這個 team 還沒有寫專案須知。', 'This team has no project notes yet.')),
    teamAdmin(t) ? h('div', null, link(`/teams/${t.id}/settings`, tr('編輯專案須知', 'Edit the project notes'))) : null));
  const dlg = openDialog(tr('專案須知', 'Project notes'), ...parts);
  dlg.classList.add('wide');
  for (const a of dlg.querySelectorAll('a[href^="#/"]')) a.addEventListener('click', () => dlg.close());
}
/** The "?" beside "Create project": there when a team has notes, or for whoever writes them. */
function notesButton(teams) {
  const shown = teams.filter((t) => t && (notesOf(t) || teamAdmin(t)));
  if (!shown.length) return null;
  return h('button', { class: 'help', type: 'button', title: tr('專案須知', 'Project notes'), 'aria-label': tr('專案須知', 'Project notes'),
    onclick: () => notesDialog(shown) }, '?');
}

// ---- team ------------------------------------------------------------------------------

async function pageTeam(id, tab = 'users') {
  id = Number(id);
  teamCache.delete(id);
  const t = await team(id);
  const admin = teamAdmin(t);
  const orgName = (await orgs().catch(() => [])).find((o) => o.id === t.org_id)?.name;

  const tabs = [['users', 'User'], ['groups', tr('專案群組', 'Project groups')], ['gpus', tr('伺服器與 GPU', 'Servers & GPUs')], ['usage', tr('用量與 Quota', 'Usage & quotas')], ['storages', 'Storage']];
  // Each tab for whoever may do what is on it: a team admin all of them, a role its own.
  if (can(t, 'import.run')) tabs.push(['import', tr('匯入', 'Import')]);
  if (can(t, 'registrations.decide')) tabs.push(['registrations', tr('註冊審核', 'Registrations')]);
  if (can(t, 'users.host_groups')) tabs.push(['servers', tr('主機', 'Servers')]);
  if (can(t, 'tokens.manage')) tabs.push(['tokens', tr('機器 token', 'Machine tokens')]);
  if (admin) tabs.push(['settings', tr('設定', 'Settings')]);
  if (can(t, 'audit.view')) tabs.push(['audit', tr('稽核', 'Audit')]);
  const tabBar = h('nav', { class: 'tabs' }, tabs.map(([k, label]) => h('a', { href: `#/teams/${id}/${k}`, class: k === tab ? 'active' : null }, label)));

  let body;
  switch (tab) {
    case 'groups': body = await teamGroups(t, admin); break;
    case 'gpus': body = await teamGpus(t, admin); break;
    case 'servers': body = await teamServers(t); break;
    case 'usage': body = await teamUsage(t); break;
    case 'storages': body = await teamStorages(t); break;
    case 'tokens': body = await teamTokens(t); break;
    case 'import': body = importView(t); break;
    case 'registrations': body = await teamRegistrations(t); break;
    case 'settings': body = await teamSettings(t); break;
    case 'audit': body = await auditView({ team: id }); break;
    default: body = await teamUsers(t, admin);
  }
  const crumbs = [orgAdmin(t.org_id) ? link(`/orgs/${t.org_id}`, orgName || tr('組織', 'Organization')) : h('span', null, orgName || tr('組織', 'Organization'))];
  return h('div', { class: 'page' },
    pageHead(t.name, { crumbs, sub: admin ? `uid ${showRanges(t.uid_ranges)} · gid ${showRanges(t.gid_ranges)}` : null }),
    tabBar, body);
}

async function teamUsers(t, admin) {
  const users = await api('GET', `/teams/${t.id}/users`);
  const filter = h('input', { type: 'search', placeholder: tr('搜尋 username、姓名、uid…', 'Search username, name, uid…'), autocomplete: 'off' });
  const headers = ['Username', { label: 'uid', class: 'num' }, { label: 'gid', class: 'num' }, tr('姓名', 'Name')];
  if (admin) headers.push(tr('學號', 'Student ID'), 'Email', tr('狀態', 'Status'));
  // Bulk actions (admin): tick rows, then lock / unlock / link / delete them in one go.
  const picked = new Set();
  const boxes = new Map();
  const pickAll = h('input', { type: 'checkbox', 'aria-label': tr('全選目前列出的 user', 'Select all listed users') });
  const pickedCount = h('strong');
  const bar = h('div', { class: 'row', hidden: true });
  const sync = () => {
    pickedCount.textContent = tr(`已選 ${picked.size} 人`, `${picked.size} selected`);
    bar.hidden = picked.size === 0;
    const shown = rows.filter((r) => !r.hidden);
    pickAll.checked = shown.length > 0 && shown.every((r) => picked.has(Number(r.dataset.id)));
  };
  if (admin) headers.unshift({ label: pickAll, class: 'pick' });
  const rows = users.map((u) => {
    const cells = [
      h('td', null, link(`/teams/${t.id}/users/${u.id}`, mono(u.username))),
      h('td', { class: 'num' }, u.uid), h('td', { class: 'num' }, u.gid),
      h('td', null, u.full_name || ''),
    ];
    if (admin) {
      cells.push(h('td', null, u.student_id || ''), h('td', null, u.email || ''),
        h('td', null, h('div', { class: 'chips' },
          lockBadge(u),
          u.account_id ? null : badge(tr('未綁帳號', 'no account'), 'warn'),
          !u.has_password ? badge(tr('無密碼', 'no password')) : null,
          (u.host_groups || []).map((g) => badge(g, 'accent')))));
    }
    if (admin) {
      const box = h('input', { type: 'checkbox', 'aria-label': tr(`選取 ${u.username}`, `Select ${u.username}`) });
      box.addEventListener('change', () => { if (box.checked) picked.add(u.id); else picked.delete(u.id); sync(); });
      boxes.set(u.id, box);
      cells.unshift(h('td', { class: 'pick' }, box));
    }
    const row = rowLink(`/teams/${t.id}/users/${u.id}`, ...cells);
    row.dataset.id = String(u.id);
    row.dataset.search = [u.username, u.full_name, u.uid, u.email, u.student_id, ...Object.values(u.extra || {})].filter(Boolean).join(' ').toLowerCase();
    return row;
  });
  filter.addEventListener('input', () => {
    const q = filter.value.trim().toLowerCase();
    for (const r of rows) r.hidden = q !== '' && !r.dataset.search.includes(q);
    sync();
  });
  pickAll.addEventListener('change', () => {
    for (const r of rows) {
      if (r.hidden) continue;
      const id = Number(r.dataset.id);
      if (pickAll.checked) picked.add(id); else picked.delete(id);
      boxes.get(id).checked = pickAll.checked;
    }
    sync();
  });
  const byId = new Map(users.map((u) => [u.id, u]));
  const BULK = {
    lock: [tr('停用', 'Disable'), tr('節點下一次同步後，這些人的密碼與 ssh key 都不能登入；檔案、專案群組、存放區不動。',
      'After the next sync of the nodes their passwords and ssh keys no longer sign in; files, project groups and volumes stay as they are.'), tr('停用', 'Disable'), tr('已停用', 'Disabled')],
    unlock: [tr('啟用', 'Enable'), tr('恢復這些人的密碼與 ssh key 登入。', 'Lets their passwords and ssh keys sign in again.'), tr('啟用', 'Enable'), tr('已啟用', 'Enabled')],
    link: [tr('綁定 portal 帳號', 'Link portal account'), tr('每個人綁定 login 與 username 相同的 portal 帳號：沒有就建立；已有但沒人在用的（例如刪掉的 user 留下的）就接回去，有人在用的會讓整批停下並說明是誰。帳號密碼與機器密碼相同。已綁定的人略過。',
      'Links each person to the portal account whose login equals the username: created if missing; an existing unused one (e.g. left by a deleted user) is reattached; one in use stops the whole batch and says by whom. The account password is the same as the machine password. People already linked are skipped.'), tr('綁定', 'Link'), tr('已綁定', 'Linked')],
    delete: [tr('刪除', 'Delete'), tr('連同各自的 user group 一起刪除，portal 帳號保留。名下還有存放區，或 NAS 上還有他的檔案（家目錄也算）的人，會讓整批停下。',
      'Deletes them together with their user groups; portal accounts are kept. Anyone who still owns volumes, or still has files on the NAS (home folder included), stops the whole batch.'), tr('刪除', 'Delete'), tr('已刪除', 'Deleted')],
  };
  const runBulk = (action) => {
    const [title, message, verb, done] = BULK[action];
    const names = [...picked].map((id) => byId.get(id).username);
    const sep = tr('、', ', ');
    const list = names.length > 30 ? tr(`${names.slice(0, 30).join(sep)} …等 ${names.length} 人`, `${names.slice(0, 30).join(sep)} … ${names.length} in all`) : names.join(sep);
    confirmAction({
      title: tr(`${title} ${names.length} 人？`, `${title} ${names.length} ${names.length === 1 ? 'user' : 'users'}?`),
      message: tr(`${message}全部一起完成，任何一人失敗就整批不動。\n${list}`, `${message} All or nothing: if any one fails, nothing changes.\n${list}`),
      confirmText: verb,
      typed: action === 'delete' ? String(names.length) : undefined,
      onConfirm: async () => {
        const r = await api('POST', `/teams/${t.id}/users/bulk`, { action, users: [...picked] });
        toast(r.changed.length ? tr(`${done} ${r.changed.length} 人`, `${done} ${r.changed.length} ${r.changed.length === 1 ? 'user' : 'users'}`) : tr('沒有需要變更的人', 'Nobody needed a change'));
        teamCache.delete(t.id);
        await refresh();
      },
    });
  };
  bar.append(pickedCount,
    ...['lock', 'unlock', 'link'].map((a) => h('button', { type: 'button', onclick: () => runBulk(a) }, BULK[a][0])),
    h('button', { type: 'button', class: 'danger', onclick: () => runBulk('delete') }, BULK.delete[0]),
    h('button', { type: 'button', class: 'ghost', onclick: () => { picked.clear(); for (const b of boxes.values()) b.checked = false; sync(); } }, tr('取消選取', 'Clear selection')));
  const create = admin ? h('button', { class: 'primary', type: 'button', onclick: () => createUser(t) }, tr('新增 user', 'New user')) : null;
  return panel(null, { flush: true },
    h('div', { class: 'panel-head' }, h('div', { class: 'row' }, filter, h('span', { class: 'muted small' }, tr(`${users.length} 人`, `${users.length} users`))), create),
    admin ? h('div', { class: 'panel-head bulk' }, bar) : null,
    table(headers, rows, tr('還沒有 user。', 'No users yet.')));
}

function createUser(t) {
  formDialog({
    title: tr('新增 user', 'New user'), intro: tr('uid / gid 留空會在 team 範圍內自動配最小可用的號碼；同時建立同名的 user group。',
      'Leave uid / gid empty to get the lowest free number in the team\'s range; a user group of the same name is created too.'),
    fields: [
      { name: 'username', label: 'Username', required: true, hint: tr('小寫英數、- 與 _，以字母開頭', 'Lower-case letters, digits, - and _, starting with a letter') },
      { name: 'full_name', label: tr('姓名', 'Full name') },
      { name: 'uid', label: 'uid', type: 'number', placeholder: tr('同學號／員工編號', 'same as the student / employee ID') },
      { name: 'gid', label: 'gid', type: 'number', placeholder: tr('同 uid', 'same as uid') },
      { name: 'password', label: tr('初始密碼', 'Initial password'), type: 'password', autocomplete: 'new-password', hint: tr('留空則無法用密碼登入節點', 'Leave empty and the user cannot sign in to the nodes with a password') },
      { name: 'link', label: tr('portal 帳號', 'Portal account'), type: 'select', value: 'none',
        options: [['none', tr('不綁定', 'Do not link')], ['existing', tr('綁定既有帳號', 'Link an existing account')], ['new', tr('建立新帳號（同密碼）', 'Create a new account (same password)')]] },
      { name: 'login', label: tr('portal 登入名稱', 'Portal login'), placeholder: tr('綁定或建立時填', 'Fill in when linking or creating'), wide: true },
      ...profileFields().slice(1),
      { name: 'note', label: tr('備註（只有管理者看得到）', 'Note (only admins see it)'), wide: true },
    ],
    submitText: tr('新增', 'Add'),
    onSubmit: async (v) => {
      if (!v.student_id) throw new Error(tr('請填學號／員工編號', 'Fill in the student / employee ID'));
      const body = { username: v.username, ...profilePatch({}, v) };
      for (const k of Object.keys(body)) if (body[k] === '') delete body[k];
      for (const k of ['uid', 'gid']) if (v[k] != null) body[k] = v[k];
      if (v.note) body.admin_extra = { note: v.note };
      if (v.password) body.password = v.password;
      if (v.link === 'existing') {
        if (!v.login) throw new Error(tr('請填要綁定的 portal 帳號', 'Fill in the portal account to link'));
        body.account = v.login;
      } else if (v.link === 'new') {
        if (!v.password) throw new Error(tr('建立 portal 帳號需要初始密碼', 'Creating a portal account needs an initial password'));
        body.new_account = { login: v.login || v.username, display_name: v.full_name || '' };
      }
      const u = await api('POST', `/teams/${t.id}/users`, body);
      toast(tr(`已新增 ${u.username}（uid ${u.uid}）`, `Added ${u.username} (uid ${u.uid})`));
      go(`/teams/${t.id}/users/${u.id}`);
    },
  });
}

/** Approving a project: what was asked for is shown, and the quota can be another. */
/** Approving a submitted draft: it becomes the project group with its volumes. */
function approveDialog(d) {
  formDialog({
    title: tr(`同意 ${groupLabel(d)}？`, `Approve ${groupLabel(d)}?`), columns: 1, submitText: tr('同意', 'Approve'),
    intro: d.description ? tr(`用途說明：${d.description}`, `What it is for: ${d.description}`) : tr('申請人沒有填用途說明。', 'No description was given.'),
    fields: [quotaField(d.quota, tr(`申請的是 ${quotaText(d.quota)}`, `${quotaText(d.quota)} was asked for`))],
    onSubmit: async (f) => {
      const g = await api('POST', `/drafts/${d.id}/approve`, { quota: quotaBytes(f.quota) });
      toast(tr(`已同意 ${groupLabel(g)}`, `Approved ${groupLabel(g)}`));
      go(`/groups/${g.id}`);
    },
  });
}
function rejectDialog(d) {
  formDialog({
    title: tr(`退回 ${groupLabel(d)}？`, `Send back ${groupLabel(d)}?`), columns: 1, submitText: tr('退回', 'Send back'), danger: true,
    fields: [{ name: 'reason', label: tr('原因（申請人看得到）', 'Reason (shown to whoever asked)'), wide: true }],
    onSubmit: async (f) => { await api('POST', `/drafts/${d.id}/reject`, { reason: f.reason }); toast(tr('已退回', 'Sent back')); await refresh(); },
  });
}
const DRAFT_STATUS = { draft: [tr('草稿', 'draft'), ''], submitted: [tr('審核中', 'waiting for review'), 'warn'], rejected: [tr('已退回', 'sent back'), 'danger'] };
const draftBadge = (d) => badge(DRAFT_STATUS[d.status][0], DRAFT_STATUS[d.status][1]);
// Subgroups (DESIGN §2.12) right below the group above them, in the order given; one whose
// group above is not on the list stands on its own. A group with subgroups gets a triangle
// that folds them away (remembered on this browser, like the usage page's panels); the names
// keep a column for it once any group on the list has one. `row(g, nameCell)` makes a row,
// `hidden(g)` hides one for reasons of the caller's, asked again on every refresh().
function groupTree(groups, { title, row, hidden = () => false }) {
  const listed = new Set(groups.map((g) => g.id));
  const under = new Map();
  for (const g of groups) {
    const p = listed.has(g.parent_id) ? g.parent_id : null;
    if (!under.has(p)) under.set(p, []);
    under.get(p).push(g);
  }
  const tree = [];
  const walk = (p, ups) => { for (const g of under.get(p) || []) { tree.push([g, ups]); walk(g.id, [...ups, g.id]); } };
  walk(null, []);
  const trunk = under.size > 1;
  const below = (id) => (under.get(id) || []).reduce((n, c) => n + 1 + below(c.id), 0);
  const folded = new Set([...foldedKeys()].filter((k) => k.startsWith('group:')).map((k) => Number(k.slice(6))));
  const parts = new Map();
  const refresh = () => {
    for (const [g, ups] of tree) {
      const { tr: r, twist, count } = parts.get(g.id);
      r.hidden = hidden(g) || ups.some((u) => folded.has(u));
      if (twist) {
        twist.setAttribute('aria-expanded', String(!folded.has(g.id)));
        count.hidden = !folded.has(g.id);
      }
    }
  };
  const rows = tree.map(([g, ups]) => {
    const n = below(g.id);
    const many = tr(`${n} 個子群組`, `${n} subgroup${n > 1 ? 's' : ''}`);
    const twist = n ? h('button', { type: 'button', class: 'twist', title: tr(`收合 / 展開 ${many}`, `Fold / unfold ${many}`),
      onclick: () => {
        if (folded.has(g.id)) folded.delete(g.id); else folded.add(g.id);
        rememberFold(`group:${g.id}`, folded.has(g.id));
        refresh();
      } }, h('span', { 'aria-hidden': 'true' }, '▸')) : null;
    const count = n ? h('div', { class: 'muted small' }, tr(`已收起 ${many}`, `${many} folded`)) : null;
    const name = h('div', null, title(g), count);
    const r = row(g, h('td', { class: 'name', vars: { '--depth': ups.length } },
      trunk ? h('div', { class: 'row nowrap twisty' }, twist || h('span', { class: 'twist-gap' }), name) : name));
    parts.set(g.id, { tr: r, twist, count });
    return r;
  });
  refresh();
  return { rows, refresh };
}

async function teamGroups(t, admin) {
  const [groups, users, drafts] = await Promise.all([api('GET', `/teams/${t.id}/groups`), api('GET', `/teams/${t.id}/users`),
    api('GET', `/teams/${t.id}/drafts`).catch(() => [])]);
  const names = new Map(users.map((u) => [u.id, personLabel(u.username, u.full_name)]));
  const showUserGroups = h('input', { type: 'checkbox' });
  // One's own first, then those one is in, then those one only sees; team-everyone, which
  // has everybody in it, after one's projects. The server's order within each.
  const rank = (g) => (me.owner_of.includes(g.id) ? 0 : me.admin_of.includes(g.id) ? 1 : g.kind === 'everyone' ? 3
    : me.member_of.includes(g.id) ? 2 : 4);
  groups.sort((a, b) => rank(a) - rank(b));
  const { rows, refresh } = groupTree(groups, {
    title: (g) => (g.display_name ? [link(`/groups/${g.id}`, g.display_name), h('div', { class: 'muted small' }, mono(g.name))] : link(`/groups/${g.id}`, mono(g.name))),
    hidden: (g) => g.kind === 'user' && !showUserGroups.checked,
    row: (g, name) => rowLink(`/groups/${g.id}`, name,
      h('td', { class: 'num' }, g.gid),
      h('td', null, g.kind === 'user' ? badge('user group') : g.kind === 'everyone' ? badge(tr('team-everyone：所有人', 'team-everyone: everybody'), 'ok')
        : [badge(g.parent_id ? tr('子群組', 'subgroup') : tr('專案', 'project'), 'accent'), ' ', statusBadge(g), g.visibility === 'private' ? [' ', privateBadge()] : null]),
      h('td', null, g.kind === 'everyone' ? 'root' : g.owner_user_id ? names.get(g.owner_user_id) ?? `#${g.owner_user_id}` : h('span', { class: 'faint' }, '—')),
      h('td', null, me.owner_of.includes(g.id) ? badge('owner', 'accent') : me.admin_of.includes(g.id) ? badge('admin', 'accent') : me.member_of.includes(g.id) ? badge(tr('成員', 'member')) : null)),
  });
  showUserGroups.addEventListener('change', refresh);
  const projects = groups.filter((g) => g.kind !== 'user').length;
  let create = null;
  if (admin) {
    create = h('button', { class: 'primary', type: 'button', onclick: () => autoId(formDialog({
      title: tr('建立專案群組', 'Create project group'),
      fields: [
        ...GROUP_NAME_FIELDS,
        { name: 'gid', label: 'gid', type: 'number', placeholder: tr('自動', 'auto') },
        { name: 'owner', label: tr('Owner（username）', 'Owner (username)'), list: 'dl-users-' + t.id, placeholder: tr('可留空', 'optional') },
        quotaField(null), descriptionField(),
      ],
      submitText: tr('建立', 'Create'),
      onSubmit: async (v) => {
        checkGroupId(v.name);
        const body = { name: v.name, display_name: v.display_name, visibility: v.visibility, description: v.description || '', quota: quotaBytes(v.quota) };
        if (v.gid != null) body.gid = v.gid;
        if (v.owner) body.owner = v.owner;
        const g = await api('POST', `/teams/${t.id}/groups`, body);
        await loadMe();
        go(`/groups/${g.id}`);
      },
    }).querySelector('form')) }, tr('建立專案群組', 'Create project group'));
  }
  const mine = myUserIn(t.id);
  if (mine) {
    create = [notesButton([t]), h('button', { class: admin ? '' : 'primary', type: 'button', onclick: () => createProject(t.id) }, tr('建立專案', 'Create project')), create];
  }
  // Drafts: one's own, and those waiting for whoever decides (DESIGN §2.9).
  const draftRows = drafts.map((d) => rowLink(`/drafts/${d.id}`,
    h('td', null, link(`/drafts/${d.id}`, groupLabel(d)), d.display_name ? h('div', { class: 'muted small' }, mono(d.name)) : null),
    h('td', null, names.get(d.owner_user_id) ?? '—'),
    h('td', null, draftBadge(d), d.status === 'rejected' && d.reason ? h('div', { class: 'muted small' }, d.reason) : null),
    h('td', { class: 'num' }, quotaText(d.quota)),
    h('td', { class: 'actions' }, d.status === 'submitted' && can(t, 'groups.approve') ? [
      h('button', { class: 'small primary', type: 'button', onclick: () => approveDialog(d) }, tr('同意', 'Approve')),
      h('button', { class: 'small danger', type: 'button', onclick: () => rejectDialog(d) }, tr('退回', 'Send back'))] : null)));
  const decide = draftRows.length ? panel(tr('專案草稿與申請', 'Drafts and requests'), { flush: true },
    table([tr('專案', 'Project'), tr('申請人', 'Asked by'), tr('狀態', 'Status'), { label: tr('容量上限', 'Quota'), class: 'num' }, ''], draftRows)) : null;
  return h('div', { class: 'stack' },
    h('datalist', { id: 'dl-users-' + t.id }, users.map((u) => h('option', { value: u.username }))),
    decide,
    panel(null, { flush: true },
      h('div', { class: 'panel-head' },
        h('label', { class: 'check' }, showUserGroups, h('span', null, tr(`也顯示 user group（每個 user 一個，共 ${groups.length - projects} 個）`,
          `Also show user groups (one per user, ${groups.length - projects} in all)`))),
        create ? h('div', { class: 'row nowrap' }, create) : null),
      h('div', { class: 'tree' }, table([tr('專案群組', 'Project group'), { label: 'gid', class: 'num' }, tr('種類', 'Kind'), 'Owner', tr('你', 'You')], rows, tr('還沒有專案群組。', 'No project groups yet.')))));
}

// Usage per mount point (DESIGN §10.11): the dataset as a whole, and each group the asker
// may see on the group list; of the users, everybody for a team admin and oneself for anybody
// else. Read from what the machine last reported, so it costs the NAS nothing.
// Panels folded away stay folded on this browser (a convenience; nothing depends on it).
const FOLDED_KEY = 'portal.folded';
function foldedKeys() {
  try { return new Set(JSON.parse(localStorage.getItem(FOLDED_KEY) || '[]')); } catch { return new Set(); }
}
function rememberFold(key, folded) {
  try {
    const keys = foldedKeys();
    if (folded) keys.add(key); else keys.delete(key);
    localStorage.setItem(FOLDED_KEY, JSON.stringify([...keys]));
  } catch { /* storage blocked */ }
}

/** A panel whose body folds away under its title; the body is built the first time it opens. */
function foldPanel({ key, title, actions, flush, body }) {
  let open = !foldedKeys().has(key);
  let built = false;
  const content = h('div', { class: 'panel-body' + (flush ? ' flush' : '') });
  const toggle = h('button', { type: 'button', class: 'fold-toggle', title: tr('收合 / 展開', 'Fold / unfold') },
    h('span', { class: 'fold-chev', 'aria-hidden': 'true' }), h('h2', null, title));
  const section = h('section', { class: 'panel fold' },
    h('div', { class: 'panel-head' }, toggle, actions ? h('div', { class: 'row' }, actions) : null), content);
  const show = () => {
    section.classList.toggle('folded', !open);
    toggle.setAttribute('aria-expanded', String(open));
    content.hidden = !open;
    if (open && !built) {
      built = true;
      content.replaceChildren(...body().filter(Boolean));
    }
  };
  toggle.addEventListener('click', () => { open = !open; rememberFold(key, !open); show(); });
  show();
  return section;
}

// One kind of row of a mount point's usage (DESIGN §10.11), a page at a time and largest
// first: a team with thousands of projects never sends them all at once.
const USAGE_PAGE = 50;
function usageList({ m, kind, title, size, others = 0, detail = false, onEdit }) {
  const state = { q: '', others: false, offset: 0, total: 0, rows: [] };
  const list = h('div');
  const count = h('span', { class: 'muted small' });
  const search = h('input', { type: 'search', 'aria-label': tr('搜尋', 'Search'),
    placeholder: kind === 'user' ? tr('搜尋 username 或 uid…', 'Search a username or uid…') : tr('搜尋群組名稱或 gid…', 'Search a group name or gid…') });
  const showOthers = h('input', { type: 'checkbox' });
  let seq = 0;
  const load = async () => {
    const mine = ++seq;
    const args = new URLSearchParams({ kind, limit: USAGE_PAGE, offset: state.offset });
    if (state.q) args.set('q', state.q);
    if (state.others) args.set('others', '1');
    let page;
    try { page = await api('GET', `/mounts/${m.id}/usage/rows?${args}`); } catch (e) { return list.replaceChildren(h('p', { class: 'empty' }, describe(e))); }
    if (mine !== seq) return undefined; // a newer one is on its way
    // Past the end, as rows went away meanwhile: the last page there is.
    if (!page.rows.length && page.total && state.offset) {
      state.offset = Math.floor((page.total - 1) / USAGE_PAGE) * USAGE_PAGE;
      return load();
    }
    state.rows = page.rows;
    state.total = page.total;
    return draw();
  };
  const name = (r) => (kind === 'user' ? mono(r.name)
    : [link(`/groups/${r.id}`, r.label), detail && r.personal ? h('span', { class: 'muted small' }, tr('（user group）', ' (user group)')) : null,
      r.label !== r.name ? h('div', { class: 'muted small' }, mono(r.name)) : null]);
  const limitCell = (r) => (detail ? h('td', null, limitText(r.limit), r.own ? [' ', badge(tr('個別', 'own'), 'accent')] : null,
    m.quota_mode === 'enforce' && r.on_nas != null && (r.on_nas || null) !== r.limit ? h('div', { class: 'muted small' }, tr(`NAS 上目前是 ${limitText(r.on_nas || null)}，下一輪同步`, `the NAS has ${limitText(r.on_nas || null)} for now; synced next round`)) : null,
    m.quota_mode === 'observe' && r.on_nas ? h('div', { class: 'muted small' }, tr(`NAS 上已有 ${sizeText(r.on_nas)}`, `the NAS has ${sizeText(r.on_nas)} set`)) : null)
    : h('td', null, limitText(r.limit)));
  const row = (r) => {
    const cells = [h('td', null, name(r)),
      kind === 'group' && !detail ? h('td', null, r.personal ? badge('user group') : [badge(tr('專案', 'project'), 'accent'), r.private ? [' ', privateBadge()] : null]) : null,
      h('td', { class: 'num muted' }, r.xid), h('td', null, usageBar(r.used, r.limit)), limitCell(r),
      onEdit ? h('td', { class: 'actions' }, h('button', { class: 'small', type: 'button', onclick: (ev) => { ev.stopPropagation(); onEdit(r, load); } }, tr('調整', 'Change'))) : null];
    return kind === 'group' ? rowLink(`/groups/${r.id}`, ...cells) : h('tr', null, ...cells);
  };
  const headers = [kind === 'user' ? 'Username' : tr('群組', 'Group'), kind === 'group' && !detail ? tr('種類', 'Kind') : null,
    { label: kind === 'user' ? 'uid' : 'gid', class: 'num' }, tr('用量', 'Used'), tr('上限', 'Limit'), onEdit ? '' : null].filter((x) => x != null);
  const draw = () => {
    const pages = Math.max(1, Math.ceil(state.total / USAGE_PAGE));
    const at = Math.floor(state.offset / USAGE_PAGE) + 1;
    const go = (n) => { state.offset = (n - 1) * USAGE_PAGE; load(); };
    const empty = state.q ? tr('沒有符合的。', 'Nothing matches.') : kind === 'user' ? tr('沒有資料。', 'Nothing to show.') : tr('沒有你看得到的群組。', 'No group you may see.');
    list.replaceChildren(table(headers, state.rows.map(row), empty),
      pages > 1 ? h('div', { class: 'panel-foot pager' },
        h('button', { type: 'button', class: 'small', disabled: at <= 1, onclick: () => go(at - 1) }, tr('上一頁', 'Previous')),
        h('span', { class: 'muted small' }, tr(`第 ${at} / ${pages} 頁`, `Page ${at} of ${pages}`)),
        h('button', { type: 'button', class: 'small', disabled: at >= pages, onclick: () => go(at + 1) }, tr('下一頁', 'Next'))) : null);
    count.textContent = state.q ? tr(`符合 ${state.total} 個`, `${state.total} match`) : tr(`${state.total} 個，用量多的在前`, `${state.total}, largest first`);
  };
  let timer = null;
  search.addEventListener('input', () => { clearTimeout(timer); timer = setTimeout(() => { state.q = search.value.trim(); state.offset = 0; load(); }, 250); });
  showOthers.addEventListener('change', () => { state.others = showOthers.checked; state.offset = 0; load(); });
  load();
  // A search box only where there is something to look for.
  const searchable = size + others > 10;
  return h('div', { class: 'usage-list' },
    h('div', { class: 'toolbar' }, title ? h('strong', null, title) : null, searchable ? search : null,
      others ? h('label', { class: 'check small' }, showOthers, h('span', null, tr(`也顯示其他人的 user group（${others} 個）`, `Also other people's user groups (${others})`))) : null,
      count),
    list);
}

async function teamUsage(t) {
  const views = await api('GET', `/teams/${t.id}/usage`);
  if (!views.length) return h('p', { class: 'muted' }, tr('這個 team 還沒有掛載點。', 'This team has no mount points yet.'));
  // The dataset as a whole, on the mount point's own line.
  const whole = (m) => {
    const s = m.space;
    if (!s) return h('span', { class: 'space-inline muted', title: tr('執行工作的機器下一輪回報時就會有', 'Comes with the machine\'s next report') }, tr('還沒有整體用量', 'no totals yet'));
    const total = s.used + s.available;
    const pct = total ? Math.round((s.used / total) * 100) : 0;
    return h('span', { class: 'space-inline' },
      h('span', null, h('strong', null, sizeText(s.used)), ` / ${sizeText(total)}（${pct}%）`),
      h('span', { class: 'usage-track' }, h('span', { class: 'usage-fill' + (pct >= 95 ? ' over' : pct >= 85 ? ' near' : ''), vars: { '--pct': `${pct}%` } })),
      h('span', { class: 'muted' }, tr(`剩 ${sizeText(s.available)}`, `${sizeText(s.available)} free`),
        s.snapshots ? tr(` · 快照 ${sizeText(s.snapshots)}`, ` · snapshots ${sizeText(s.snapshots)}`) : null));
  };
  const parts = views.map((v) => {
    const m = v.mount;
    const measured = m.dataset && m.quota_mode !== 'off';
    const title = mono(`${m.nfs_host}:${m.nfs_path}`);
    const actions = [measured ? whole(m) : null,
      v.all || isSys() ? link(`/quotas/${m.id}`, measured ? tr('設定', 'Settings') : tr('設定…', 'Set up…')) : null];
    const key = `usage:${m.id}`;
    if (!measured) {
      return foldPanel({ key, title, actions, body: () => [h('p', { class: 'muted' }, m.dataset
        ? tr('這個掛載點的 quota 關閉了，不讀用量。', 'Quotas are off here, so usage is not read.')
        : tr('這個掛載點沒有設定 ZFS dataset，讀不到用量（由 system admin 設定）。', 'This mount point names no ZFS dataset, so usage cannot be read (a system admin sets it).'))] });
    }
    const body = () => {
      const notes = [];
      if (m.quota_problem) notes.push(h('p', { class: 'notice warn' }, tr(`上一次和 NAS 同步失敗（${fmtTime(m.quota_seen_at)}）：${m.quota_problem}`, `The last sync with the NAS failed (${fmtTime(m.quota_seen_at)}): ${m.quota_problem}`)));
      // What the rows do not account for: files of other uids or gids, and snapshots. Only for
      // whoever sees every row; anybody else sees a part of the team.
      if (v.all && m.space) {
        for (const [tally, what] of [[v.users, tr('每個人', 'the users')], [v.groups, tr('群組', 'the groups')]]) {
          if (!tally.count && !tally.others) continue;
          const rest = Math.max(0, m.space.used - m.space.snapshots - tally.used);
          notes.push(h('p', { class: 'muted small' }, tr(`${what}合計 ${sizeText(tally.used)}；其餘 ${sizeText(rest)} 不屬於列出的任何一個（root、已不在 portal 的 uid / gid 等），快照另計`,
            `${what} come to ${sizeText(tally.used)}; the other ${sizeText(rest)} belong to none of them (root, uids / gids the portal no longer has, …); snapshots aside`)));
        }
      }
      const both = m.quota_users && (m.quota_projects || m.quota_user_groups);
      return [
        notes.length ? h('div', { class: 'panel-note' }, ...notes) : null,
        m.quota_users ? usageList({ m, kind: 'user', title: both ? tr('每個人', 'Per user') : null, size: v.users.count }) : null,
        m.quota_projects || m.quota_user_groups ? usageList({ m, kind: 'group', title: both ? tr('群組', 'Groups') : null, size: v.groups.count, others: v.groups.others }) : null,
        m.quota_seen_at ? h('div', { class: 'panel-foot muted small' }, tr(`NAS 在 ${fmtTime(m.quota_seen_at)} 回報，約每 5 分鐘更新。`, `Reported by the NAS at ${fmtTime(m.quota_seen_at)}; refreshed about every 5 minutes.`)) : null,
      ];
    };
    return foldPanel({ key, title, actions, flush: true, body });
  });
  return h('div', { class: 'stack' }, ...parts);
}

// NFS shares as machines mount them (DESIGN §10.8). A storage below one is covered by it;
// one that covers nothing is allowed and does nothing until such a storage is registered.
function mountsPanel(t, mounts, storages, idents = []) {
  // What gets mounted on the portal's side is the system admin's to say; which identity a
  // mount point is for, the org admin's (DESIGN §2.11).
  const admin = isSys();
  const byId = new Map(idents.map((i) => [i.id, i]));
  // No identity on a mount point is the org's default identity (DESIGN §2.11).
  const dflt = idents.find((i) => i.default) || null;
  const rows = mounts.map((m) => {
    const covered = storages.filter((x) => x.mount_path === m.nfs_path && x.nfs_host === m.nfs_host);
    return h('tr', null,
      h('td', null, mono(m.nfs_host)),
      h('td', null, mono(m.nfs_path)),
      h('td', null, m.dataset ? [link(`/quotas/${m.id}`, tr('用量與 quota', 'Usage & quotas')), h('div', { class: 'muted small' }, mono(m.dataset), ` · ${QUOTA_MODE[m.quota_mode]}`)]
        : admin ? link(`/quotas/${m.id}`, tr('設定 dataset…', 'Set the dataset…')) : h('span', { class: 'muted' }, '—')),
      h('td', null, covered.length ? covered.map((x, i) => [i ? '、' : null, link(`/storages/${x.id}`, x.name)])
        : h('span', { class: 'muted' }, tr('目前沒有 storage 在它底下', 'No storage is below it yet'))),
      h('td', null, identBadge(m.identity ? byId.get(m.identity) || { name_zh: `#${m.identity}`, name_en: `#${m.identity}`, key: '' } : dflt) || '—'),
      h('td', { class: 'actions' }, orgAdmin(t.org_id) ? h('button', { class: 'small', type: 'button', onclick: () => formDialog({
        title: tr(`${m.nfs_path} 的身分`, `Identity of ${m.nfs_path}`), columns: 1,
        intro: tr('屬於某個身分的掛載點，只有那個身分的成員看得到它、它上面的 storage、存放區與用量；team admin 也一樣。（容器內的掛載與 NAS 上的權限之後才套用。）',
          'A mount point of an identity, with its storages, volumes and usage, is only seen by members of that identity, team admins included. (Mounts in containers and permissions on the NAS follow later.)'),
        fields: [{ name: 'identity', label: tr('身分', 'Identity'), type: 'select', value: m.identity ? String(m.identity) : '', wide: true,
          options: [['', dflt ? identName(dflt) : '—'], ...idents.filter((i) => i !== dflt).map((i) => [String(i.id), identName(i)])] }],
        onSubmit: (v) => act(() => api('PATCH', `/mounts/${m.id}`, { identity: v.identity ? Number(v.identity) : null }), tr('已儲存', 'Saved')),
      }) }, tr('身分', 'Identity')) : null,
        admin ? h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
        title: tr(`移除掛載點 ${m.nfs_path}？`, `Remove mount point ${m.nfs_path}?`), confirmText: tr('移除', 'Remove'),
        message: tr('只移除這筆設定，NAS 和已經搬好的資料都不受影響。之後它底下的 storage 只有 team admin 能匯入舊資料。',
          'Only this setting goes; the NAS and what was already moved stay as they are. Afterwards only team admins import old data into storages below it.'),
        onConfirm: () => act(() => api('DELETE', `/mounts/${m.id}`), tr('已移除掛載點', 'Mount point removed')),
      }) }, tr('移除', 'Remove')) : null));
  });
  const add = admin ? h('button', { type: 'button', onclick: () => formDialog({
    title: tr('新增掛載點', 'Add mount point'), submitText: tr('新增', 'Add'),
    intro: tr('NAS 上實際分享出來、執行工作的機器掛載的那一層，例如 storage 在 /mnt/MainPool/DS/ManagedData，掛載點就是 /mnt/MainPool/DS。舊資料只能在同一個掛載點裡搬進 storage（改名，不複製）。不檢查它底下有沒有 storage：之後登記的 storage 只要在它底下就自動套用。執行工作的機器（portal-agent jobs）有掛載權限時會自己把它掛到 /mnt/account-portal/<位址>/<路徑>；移除掛載點不會自動卸載。',
      'The level the NAS actually shares and the machine doing the jobs mounts: for a storage at /mnt/MainPool/DS/ManagedData that is /mnt/MainPool/DS. Old data can only be moved into a storage from within the same mount point (a rename, no copy). Whether a storage is below it is not checked: one registered later is covered from then on. The machine doing the jobs (portal-agent jobs) mounts it by itself at /mnt/account-portal/<address>/<path> when it may mount; removing a mount point does not unmount it.'),
    fields: [
      { name: 'nfs_host', label: tr('NAS 位址', 'NAS address'), required: true, placeholder: '10.0.0.7', value: storages[0]?.nfs_host || '' },
      { name: 'nfs_path', label: tr('NAS 上的路徑', 'Path on the NAS'), required: true, placeholder: (storages[0]?.nfs_path || '/mnt/pool/Storage').replace(/\/[^/]+\/?$/, '') || '/mnt/pool' },
    ],
    onSubmit: async (v) => {
      await api('POST', `/teams/${t.id}/mounts`, v);
      toast(tr('已新增掛載點', 'Mount point added'));
      await refresh();
    },
  }) }, tr('新增掛載點', 'Add mount point')) : null;
  return panel(tr('掛載點', 'Mount points'), { flush: true, actions: add,
    sub: tr('涵蓋 storage 的 NFS 分享，只有 system admin 能新增或移除。有掛載點涵蓋的 storage，存放區的管理者可以把同一個掛載點底下自己的舊資料夾搬進存放區',
      'NFS shares that cover storages; only a system admin adds or removes them. Where one covers a storage, the managers of a volume may move old folders of their own from the same mount point into the volume') },
    table([tr('NAS 位址', 'NAS address'), tr('路徑', 'Path'), 'Quota', tr('涵蓋的 storage', 'Storages it covers'), tr('身分', 'Identity'), ''], rows, tr('還沒有掛載點。', 'No mount points yet.')));
}

async function teamStorages(t) {
  const [list, mounts, idents] = await Promise.all([api('GET', `/teams/${t.id}/storages`), api('GET', `/teams/${t.id}/mounts`).catch(() => []),
    api('GET', `/orgs/${t.org_id}/identities`).then((r) => r.identities).catch(() => [])]);
  const rows = list.map((s) => rowLink(`/storages/${s.id}`,
    h('td', null, link(`/storages/${s.id}`, s.name)),
    h('td', null, mono(s.nfs_host)),
    h('td', null, mono(s.nfs_path))));
  const register = orgAdmin(t.org_id) ? h('button', { class: 'primary', type: 'button', onclick: () => formDialog({
    title: tr('登記 storage', 'Register storage'), intro: tr('登記 NAS 的位址與匯出路徑。節點把它掛在哪裡由節點自己決定，agent 會從掛載資訊找到它。',
      'Register the NAS address and export path. Where a node mounts it is up to the node; the agent finds it from the mount table.'),
    fields: [
      { name: 'name', label: tr('名稱', 'Name'), required: true, placeholder: 'nas07', wide: true },
      { name: 'nfs_host', label: tr('NAS 位址', 'NAS address'), required: true, placeholder: '10.0.0.7', hint: tr('數字 IP，與節點 mount 時用的相同', 'Numeric IP, the same one the nodes mount with') },
      { name: 'nfs_path', label: tr('NAS 上的路徑', 'Path on the NAS'), required: true, placeholder: '/volume1/nas07' },
    ],
    submitText: tr('登記', 'Register'),
    onSubmit: async (v) => {
      const s = await api('POST', `/teams/${t.id}/storages`, v);
      go(`/storages/${s.id}`);
    },
  }) }, tr('登記 storage', 'Register storage')) : null;
  return h('div', { class: 'stack' }, panel(null, { flush: true },
    register ? h('div', { class: 'panel-head' }, h('span'), register) : null,
    table([tr('名稱', 'Name'), tr('NAS 位址', 'NAS address'), tr('路徑', 'Path')], rows, tr('這個 team 還沒有 storage。', 'This team has no storage yet.'))),
    mountsPanel(t, mounts, list, idents));
}

async function teamTokens(t) {
  const [tokens, storages] = await Promise.all([api('GET', `/teams/${t.id}/tokens`), api('GET', `/teams/${t.id}/storages`).catch(() => [])]);
  const sName = new Map(storages.map((s) => [s.id, s.name]));
  const rows = tokens.map((k) => h('tr', null,
    h('td', null, k.name),
    h('td', null, k.storage_id ? badge(tr(`storage：${sName.get(k.storage_id) ?? '#' + k.storage_id}`, `storage: ${sName.get(k.storage_id) ?? '#' + k.storage_id}`)) : badge(tr('節點', 'node'), 'accent')),
    h('td', null, fmtTime(k.last_used_at)),
    h('td', null, k.revoked_at ? badge(tr(`已撤銷 ${fmtTime(k.revoked_at)}`, `revoked ${fmtTime(k.revoked_at)}`), 'danger') : badge(tr('有效', 'valid'), 'ok')),
    h('td', { class: 'actions' }, k.revoked_at ? null : h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
      title: tr(`撤銷 ${k.name}？`, `Revoke ${k.name}?`),
      message: tr('用這個 token 的機器下一次同步就會被拒絕，帳號維持最後一次同步的狀態。', 'The machine using this token is refused at its next sync; its accounts stay as of the last sync.'),
      confirmText: tr('撤銷', 'Revoke'),
      onConfirm: () => act(() => api('DELETE', `/teams/${t.id}/tokens/${k.id}`), tr('已撤銷', 'Revoked')),
    }) }, tr('撤銷', 'Revoke')))));
  const issue = h('button', { class: 'primary', type: 'button', onclick: () => formDialog({
    title: tr('簽發節點 token', 'Issue node token'), intro: tr('一台機器一個 token，以機器命名。明文只顯示這一次。', 'One token per machine, named after the machine. The token is shown in clear only this once.'), columns: 1,
    fields: [{ name: 'name', label: tr('機器名稱', 'Machine name'), required: true, placeholder: 'gpu-node-01' }],
    submitText: tr('簽發', 'Issue'),
    onSubmit: async (v) => {
      const r = await api('POST', `/teams/${t.id}/tokens`, { name: v.name });
      await refresh();
      secretDialog(tr(`${r.name} 的 token`, `Token for ${r.name}`), r.token, tr('在節點上執行下方「安裝節點」的指令，它會要你貼上這個 token。關掉這個視窗後就再也看不到它。',
        'Run the command under "Install a node" below on the node; it asks you to paste this token. Once you close this window you cannot see it again.'));
    },
  }) }, tr('簽發 token', 'Issue token'));
  return h('div', { class: 'stack' },
    panel(null, { flush: true },
      h('div', { class: 'panel-head' }, h('span', { class: 'muted' }, tr('節點上的 portal-agent 用 token 拉帳號與存放區清單。', 'The portal-agent on a node uses its token to fetch accounts and volumes.')), issue),
      table([tr('名稱', 'Name'), tr('用途', 'Scope'), tr('最後使用', 'Last used'), tr('狀態', 'Status'), ''], rows, tr('還沒有 token。', 'No tokens yet.'))),
    await installPanel());
}

// How to install a compute node (DESIGN §6.1): one command, built from what this portal has
// in its download directory. By address the portal shows a certificate from its own CA
// (deploy/make-ip-cert.sh): the command first checks the CA's checksum shown here, then trusts
// only that CA. By name the certificate is from a public CA, which the system trusts already.
async function installPanel() {
  const info = await api('GET', '/install').catch(() => ({ files: {} }));
  const f = info.files || {};
  const origin = location.origin;
  const byAddress = /^[\d.]+$|^\[[\da-f:.]+\]$/i.test(location.hostname);
  const missing = ['portal-agent', 'portal_nfs.tar.gz'].filter((n) => !f[n]);
  const cmd = f['ca.pem'] && byAddress
    ? `curl -fsSk ${origin}/install/files/ca.pem -o /tmp/portal-ca.pem && echo "${f['ca.pem'].sha256}  /tmp/portal-ca.pem" | sha256sum -c && curl -fsS --cacert /tmp/portal-ca.pem ${origin}/install/node.sh | sudo bash -s -- --server ${origin} --ca /tmp/portal-ca.pem`
    : `curl -fsS ${origin}/install/node.sh | sudo bash -s -- --server ${origin}`;
  const dl = (name, label) => f[name]
    ? h('li', null, h('a', { href: `/install/files/${name}`, download: name }, label), h('span', { class: 'muted small' }, ` sha256 ${f[name].sha256.slice(0, 16)}…`))
    : null;
  return panel(tr('安裝節點', 'Install a node'), { sub: tr('Ubuntu 22.04 / 24.04，x86_64', 'Ubuntu 22.04 / 24.04, x86_64') },
    missing.length ? h('p', { class: 'notice' }, tr(`portal 的下載目錄還沒有 ${missing.join('、')}：管理員用 deploy/build-downloads.sh 產生後放進 PORTAL_DOWNLOADS。`,
      `The portal's download directory does not have ${missing.join(', ')} yet: an administrator builds them with deploy/build-downloads.sh and puts them in PORTAL_DOWNLOADS.`)) : null,
    h('p', null, tr('先在上面簽發這台機器的 token，然後在節點上執行：', 'First issue a token for this machine above, then run on the node:')),
    ...copyBlock(cmd),
    f['ca.pem'] && !byAddress ? h('p', { class: 'muted small' }, tr(`節點會經由 ${location.hostname} 連線。要讓節點走內網、只信任 portal 自己的 CA，請用內網位址開這一頁再複製指令。`,
      `The node will connect through ${location.hostname}. For the node to go over the internal network and trust only the portal's own CA, open this page by its internal address and copy the command there.`)) : null,
    h('ul', { class: 'small' },
      h('li', null, tr('會詢問 token（輸入時不顯示），安裝 portal-agent、設定 sshd 讀取 portal 管理的 ssh key、用 DKMS 編譯並載入核心模組 portal_nfs，試跑一次讓你確認後，之後 portal 一有變動約一秒內同步，另每 15 分鐘一次當保險。',
        'It asks for the token (not echoed), installs portal-agent, sets sshd to read the ssh keys the portal manages, builds and loads the portal_nfs kernel module with DKMS, does a trial run for you to confirm, then syncs within about a second of any change in the portal, and every 15 minutes as a safety net.')),
      h('li', null, tr('選項加在指令最後：', 'Options go at the end of the command: '), mono('--no-kmod'), tr(' 不裝核心模組；', ' skips the kernel module; '),
        mono('--provision'), tr(' 這台也負責建立存放區的目錄（NAS 要對它保留 root；一般不需要，--jobs 那台會做）；', ' this machine also creates the volumes\' directories (the NAS has to keep root for it; usually not needed, the --jobs machine does that); '),
        mono(tr('--token-file 檔案', '--token-file FILE')), tr(' 從檔案讀 token；', ' reads the token from a file; '), mono('--yes'), tr(' 不詢問直接啟用。', ' enables without asking.')),
      h('li', null, tr('再執行一次就是升級，設定檔與 token 會保留。', 'Running it again upgrades; the configuration and token are kept.')),
      h('li', null, mono('--jobs'), tr('：給 portal 自己這台（或任何一台掛著 NAS、保留 root 的機器）。不同步帳號、不裝核心模組，只負責 NAS 上的工作：存放區一建立就建目錄、匯入舊資料夾、修正權限。任何發行版都可以。',
        ': for the portal\'s own host (or any machine that mounts the NAS with root kept). No accounts are synced and no kernel module is installed; it only does the work on the NAS: creates a volume\'s directory as soon as the volume exists, imports old folders, repairs permissions. Any distribution will do.')),
      f['ca.pem'] && byAddress ? h('li', null, tr('用位址開 portal 時瀏覽器會跳憑證警告：把下方的 CA 憑證匯入電腦（Windows：「受信任的根憑證授權單位」；macOS：鑰匙圈設為永遠信任；Firefox：設定 → 憑證 → 匯入），之後就不會再跳。',
        'Opened by address, the browser warns about the certificate: import the CA certificate below into your computer (Windows: "Trusted Root Certification Authorities"; macOS: set it to Always Trust in Keychain; Firefox: Settings → Certificates → Import) and the warning stops.')) : null),
    h('ul', { class: 'small' },
      dl('ca.pem', tr('CA 憑證（ca.pem）', 'CA certificate (ca.pem)')), dl('portal-agent', tr('portal-agent（靜態執行檔）', 'portal-agent (static binary)')),
      dl('portal_nfs.tar.gz', tr('核心模組原始碼（portal_nfs.tar.gz）', 'Kernel module source (portal_nfs.tar.gz)')),
      h('li', null, h('a', { href: '/install/node.sh' }, tr('安裝腳本 node.sh', 'Install script node.sh')))));
}

async function teamSettings(t) {
  const orgLevel = orgAdmin(t.org_id);
  const admins = await api('GET', `/teams/${t.id}/admins`).catch(() => []);
  const [roles, held] = await Promise.all([api('GET', '/roles').catch(() => ({ roles: [] })), api('GET', `/teams/${t.id}/roles`).catch(() => ({}))]);
  const fields = [
    { name: 'name', label: tr('名稱', 'Name'), value: t.name, readonly: !orgLevel },
    { name: 'default_shell', label: tr('預設 shell', 'Default shell'), value: t.default_shell },
    { name: 'uid', label: tr('uid 範圍', 'uid ranges'), value: showRanges(t.uid_ranges), readonly: !orgLevel,
      hint: orgLevel ? tr('多段用逗號分隔', 'Separate several ranges with commas') : tr('由 org admin 設定', 'Set by an org admin') },
    { name: 'gid', label: tr('專案群組的 gid 範圍', 'gid ranges for project groups'), value: showRanges(t.gid_ranges), readonly: !orgLevel, hint: tr('不能與 uid 範圍重疊', 'May not overlap the uid ranges') },
    { name: 'home_pattern', label: tr('Home 目錄', 'Home directory'), value: t.home_pattern, hint: tr('{username} 會換成 user 名稱', '{username} is replaced with the user name'), wide: true },
    { name: 'home_nfs', label: tr('新使用者的 home 建在 NAS 上的哪裡', 'Where new users\' homes are made on the NAS'), value: t.home_nfs ?? '', placeholder: '10.0.0.7:/pool/Home', wide: true,
      hint: tr('格式「位址:/路徑」：上面 Home 目錄在 {username} 之前的部分（例如 /home/）在 NAS 上對應的資料夾。建立 user 時由 portal 那台機器建立他的 home、複製模板；已經存在的 home 不會動。留空 = 不建立',
        'address:/path: the NAS directory that the home directory above names up to {username} (e.g. /home/). When a user is made, the portal\'s machine makes their home and copies the template in; a home that is there is never touched. Empty = homes are not made') },
    { name: 'home_skel', label: tr('新 home 的模板', 'Template for new homes'), value: t.home_skel ?? '/etc/skel', hint: tr('portal 那台機器上的資料夾，預設 /etc/skel；留空 = 只建空的 home', 'A directory on the portal\'s machine, /etc/skel by default; empty = an empty home') },
    { name: 'home_mode', label: tr('新 home 的權限', 'Mode of new homes'), value: t.home_mode ?? '0750', hint: tr('八進位，例如 0750、0770', 'Octal, e.g. 0750 or 0770') },
    { name: 'max_owned_groups', label: tr('每人可擁有的專案數', 'Projects each user may own'), type: 'number', value: t.max_owned_groups },
    { name: 'group_approval', label: tr('建立專案群組需要審核', 'New project groups need approval'), type: 'checkbox', value: t.group_approval, wide: true,
      hint: tr('開啟後，使用者自己建立的專案群組先是「等待審核」：不會同步到節點、不能建存放區，要 team admin 或審核員同意。管理員建立的不受影響', 'When on, a project group a user creates for themselves starts as "waiting for approval": it is not synced to the nodes and cannot get volumes until a team admin or a reviewer approves it. Those an admin creates are not affected') },
    { name: 'max_groups_per_user', label: tr('每人可加入的專案群組數', 'Project groups each user may join'), type: 'number', value: t.max_groups_per_user ?? '', placeholder: tr('不限', 'no limit') },
    { name: 'registration_mode', label: tr('自助註冊', 'Self-registration'), type: 'select', value: t.registration_mode,
      options: Object.entries(REG_MODE), hint: tr('需審核：申請進「註冊審核」頁；開放：送出就開通', 'Needs approval: applications go to the Registrations tab; open: accounts are created on submission') },
    { name: 'registration_code', label: tr('邀請碼', 'Invitation code'), value: t.registration_code ?? '', placeholder: tr('不需要', 'not required') },
  ];
  const form = makeForm({
    fields,
    onSubmit: async (v) => {
      const patch = {};
      if (v.name !== t.name) patch.name = v.name;
      if (v.default_shell !== t.default_shell) patch.default_shell = v.default_shell;
      if ((v.home_nfs || '') !== (t.home_nfs ?? '')) patch.home_nfs = v.home_nfs || null;
      if (v.home_skel !== t.home_skel) patch.home_skel = v.home_skel;
      if (v.home_mode !== t.home_mode) patch.home_mode = v.home_mode;
      if (v.home_pattern !== t.home_pattern) patch.home_pattern = v.home_pattern;
      if (v.uid !== showRanges(t.uid_ranges)) patch.uid_ranges = parseRanges(v.uid);
      if (v.gid !== showRanges(t.gid_ranges)) patch.gid_ranges = parseRanges(v.gid);
      if (v.max_owned_groups !== t.max_owned_groups) patch.max_owned_groups = v.max_owned_groups;
      if (v.group_approval !== t.group_approval) patch.group_approval = v.group_approval;
      if (v.max_groups_per_user !== (t.max_groups_per_user ?? null)) patch.max_groups_per_user = v.max_groups_per_user;
      if (v.registration_mode !== t.registration_mode) patch.registration_mode = v.registration_mode;
      if (v.registration_code !== (t.registration_code ?? '')) patch.registration_code = v.registration_code || null;
      if (!Object.keys(patch).length) return toast(tr('沒有變更', 'No changes'));
      await api('PATCH', `/teams/${t.id}`, patch);
      teamCache.delete(t.id);
      await refresh();
      toast(tr('已儲存', 'Saved'));
    },
  });
  const regUrl = `${location.origin}/#/register/${t.id}`;
  const regPanel = panel(tr('註冊連結', 'Registration link'), { sub: t.registration_mode === 'closed'
    ? tr('自助註冊目前關閉，連結打開會顯示「沒有開放」', 'Self-registration is closed; the link shows "not open"')
    : tr('把這個連結給要申請的人', 'Give this link to the people who should apply') },
    h('div', { class: 'secret' }, regUrl),
    t.registration_code ? h('p', { class: 'muted small' }, tr(`申請時要填邀請碼：${t.registration_code}`, `Applicants must enter the invitation code: ${t.registration_code}`)) : null);
  const notesForm = makeForm({
    columns: 1,
    fields: [
      { name: 'zh', label: '中文', type: 'textarea', rows: 14, value: t.project_notes?.zh || '', wide: true },
      { name: 'en', label: 'English', type: 'textarea', rows: 14, value: t.project_notes?.en || '', wide: true },
    ],
    extra: h('div', null, h('button', { type: 'button', onclick: () => notesDialog([{ ...t, project_notes: { zh: notesForm.elements.zh.value, en: notesForm.elements.en.value } }]) },
      tr('預覽', 'Preview'))),
    onSubmit: async (v) => {
      await api('PUT', `/teams/${t.id}/notes`, { zh: v.zh, en: v.en });
      teamCache.delete(t.id);
      toast(tr('已儲存', 'Saved'));
    },
  });
  const notesPanel = panel(tr('專案須知', 'Project notes'), { sub: tr('Markdown，依介面語言顯示；在「建立專案」旁的 ? 打開', 'Markdown, shown in the interface\'s language; opened by the ? beside "Create project"') }, notesForm);
  const out = [notesPanel, panel(tr('Team 設定', 'Team settings'), { sub: tr(`serial ${t.serial}：每次異動加一，節點用它判斷要不要重新同步`,
    `serial ${t.serial}: incremented on every change; the nodes use it to decide whether to sync again`) }, form), regPanel,
    panel('team admin', { sub: tr('可以管理 user、專案群組、token，並審核註冊。', 'Can manage users, project groups and tokens, and review registrations.') },
      loginChips(admins.map((a) => a.login), orgLevel, (logins) => api('PUT', `/teams/${t.id}/admins`, { accounts: logins }))),
    // Roles: part of what a team admin may do, for accounts that should not be one.
    panel(tr('角色', 'Roles'), { sub: tr('把 team admin 的一部分權限交給某個 portal 帳號，不必讓他成為 team admin', 'Hands part of what a team admin may do to a portal account, without making it a team admin') },
      h('div', { class: 'stack' }, roles.roles.map((r) => h('div', null,
        h('div', null, h('strong', null, ROLE_NAME[r.key] || r.name), h('span', { class: 'muted small' }, ` ${mono(r.key).textContent} · ${r.permissions.map((x) => PERMISSION[x] || x).join(tr('、', ', '))}`)),
        h('p', { class: 'muted small' }, ROLE_NOTE[r.key] || r.description),
        loginChips(held[r.key] || [], true, (logins) => api('PUT', `/teams/${t.id}/roles/${encodeURIComponent(r.key)}`, { accounts: logins }))))))];
  if (orgLevel) {
    out.push(panel(tr('刪除 team', 'Delete team'), null, h('div', { class: 'spread' },
      h('p', { class: 'muted' }, tr('會一併刪除所有 user、專案群組、範圍與機器 token。還有 storage 時不能刪。',
        'Also deletes all users, project groups, ranges and machine tokens. Not possible while it still has storages.')),
      h('button', { class: 'danger', type: 'button', onclick: () => confirmAction({
        title: tr(`刪除 team ${t.name}？`, `Delete team ${t.name}?`),
        message: tr('節點下一次同步時，這個 team 的帳號會全部消失。不能復原。', 'At the next sync of the nodes all accounts of this team disappear. This cannot be undone.'),
        confirmText: tr('刪除 team', 'Delete team'), typed: t.name,
        onConfirm: async (typed) => {
          await api('DELETE', `/teams/${t.id}?confirm=${encodeURIComponent(typed)}`);
          await loadMe();
          toast(tr('已刪除 team', 'Team deleted'));
          go(`/orgs/${t.org_id}`);
        },
      }) }, tr('刪除 team', 'Delete team')))));
  }
  return h('div', { class: 'stack' }, ...out);
}

// ---- user ------------------------------------------------------------------------------

/** A user's home on the NAS: made when the user was made, or when an admin asks (DESIGN §6.4). */
function homePanel(t, u, base) {
  if (!t.home_nfs || !teamAdmin(t)) return null;
  const state = { pending: [tr('等待建立', 'to be made'), 'warn'], done: [tr('已建立', 'made'), 'ok'], failed: [tr('建立失敗', 'failed'), 'danger'] }[u.home_state];
  return panel('Home', { sub: tr(`新使用者的 home 由 portal 那台機器建在 ${t.home_nfs}；已經存在的不會動`, `New users' homes are made by the portal's machine in ${t.home_nfs}; one that is there is never touched`) },
    h('div', { class: 'spread' },
      h('p', null, state ? badge(state[0], state[1]) : h('span', { class: 'muted' }, tr('建立這個 user 時還沒有設定 home 的位置', 'Made before homes were made')),
        u.home_message ? h('span', { class: 'muted small' }, ` ${u.home_message}`) : null),
      h('button', { type: 'button', disabled: u.home_state === 'pending', onclick: () => act(async () => {
        await api('POST', `${base}/home`, {});
        await refresh();
      }, tr('已排入；home 已經存在的話不會動它', 'Queued; a home that is there is left alone')) }, u.home_state === 'failed' ? tr('再試一次', 'Try again') : tr('建立 home', 'Make home'))));
}

async function pageUser(teamId, userId) {
  teamId = Number(teamId);
  const t = await team(teamId);
  const admin = teamAdmin(t);
  const u = await api('GET', `/teams/${teamId}/users/${userId}`);
  const base = `/teams/${teamId}/users/${u.id}`;
  const crumbs = [link(`/teams/${teamId}`, t.name), link(`/teams/${teamId}/users`, 'User')];
  const head = pageHead(u.username, { crumbs, sub: `uid ${u.uid} · gid ${u.gid}${u.full_name ? ' · ' + u.full_name : ''}`,
    actions: [lockBadge(u), ...(u.host_groups || []).map((g) => badge(g, 'accent'))] });

  if (!admin) {
    return h('div', { class: 'page' }, head, panel(tr('基本資料', 'Profile'), null, h('dl', { class: 'facts' },
      h('dt', null, 'Username'), h('dd', null, mono(u.username)),
      h('dt', null, tr('姓名', 'Full name')), h('dd', null, u.full_name || '—'),
      h('dt', null, 'uid / gid'), h('dd', null, `${u.uid} / ${u.gid}`))));
  }

  const keys = await api('GET', `${base}/ssh-keys`).catch(() => []);
  const profile = makeForm({
    fields: [
      { name: 'username', label: 'Username', value: u.username, hint: tr('改名會連同 user group 一起改', 'Renaming also renames the user group') },
      { name: 'full_name', label: tr('姓名', 'Full name'), value: u.full_name },
      { name: 'uid', label: 'uid', type: 'number', value: u.uid },
      { name: 'gid', label: 'gid', type: 'number', value: u.gid },
      { name: 'home', label: 'Home', value: u.home ?? '', placeholder: t.home_pattern.replace('{username}', u.username), hint: tr('留空用 team 預設', 'Leave empty for the team default') },
      { name: 'shell', label: 'Shell', value: u.shell ?? '', placeholder: t.default_shell, hint: tr('留空用 team 預設', 'Leave empty for the team default') },
      ...profileFields(u).slice(1),
      { name: 'note', label: tr('備註（只有管理者看得到）', 'Note (only admins see it)'), type: 'textarea', rows: 2, value: u.admin_extra?.note ?? '', wide: true },
      { name: 'expire_at', label: tr('到期日（只有管理者看得到）', 'Expiry date (only admins see it)'), value: u.admin_extra?.expire_at ?? '',
        hint: tr('只做紀錄，portal 不會依它停用 user', 'For the record only; the portal does not disable the user by it') },
      { name: 'locked', label: tr('鎖定', 'Locked'), type: 'checkbox', value: u.locked,
        hint: u.account_disabled
          ? tr('它的 portal 帳號已停用，所以不論這裡怎麼設都已鎖定；帳號重新啟用後照這裡', 'Its portal account is disabled, so it is locked whatever this says; once the account is enabled again, this decides')
          : tr('節點上停用密碼與 ssh key 登入，檔案與專案群組不動', 'Disables password and ssh key sign-in on the nodes; files and project groups stay') },
    ],
    extra: [
      u.admin_extra?.submitted_at ? h('p', { class: 'muted small' }, tr(`表單填寫時間：${u.admin_extra.submitted_at}`, `Form submitted: ${u.admin_extra.submitted_at}`)) : null,
      // Anything else an import put there (a custom-mapped column, vpn …), shown as is.
      ...otherFields(u).map(([k, v]) => h('p', { class: 'muted small' }, tr(`${k}：${v}`, `${k}: ${v}`))),
    ],
    onSubmit: async (v) => {
      const patch = profilePatch(u, v);
      if (v.username !== u.username) patch.username = v.username;
      const ae = { ...(u.admin_extra || {}) };
      for (const k of ['note', 'expire_at']) {
        if (v[k] === (u.admin_extra?.[k] ?? '')) continue;
        if (v[k]) ae[k] = v[k];
        else delete ae[k];
        patch.admin_extra = ae;
      }
      for (const k of ['uid', 'gid']) if (v[k] !== u[k]) patch[k] = v[k];
      for (const k of ['home', 'shell']) if (v[k] !== (u[k] ?? '')) patch[k] = v[k] || null;
      if (v.locked !== u.locked) patch.locked = v.locked;
      if (!Object.keys(patch).length) return toast(tr('沒有變更', 'No changes'));
      await api('PATCH', base, patch);
      await refresh();
      toast(tr('已儲存', 'Saved'));
    },
  });

  const host = makeForm({
    fields: [
      { name: 'docker', label: 'docker', type: 'checkbox', value: u.host_groups.includes('docker'), hint: tr('加進節點的 docker 群組', 'Add to the docker group on the nodes') },
      { name: 'sudo', label: 'sudo', type: 'checkbox', value: u.host_groups.includes('sudo'), hint: tr('加進節點的 sudo / wheel 群組', 'Add to the sudo / wheel group on the nodes') },
    ],
    submitText: tr('套用', 'Apply'),
    extra: h('div', { class: 'notice warn' }, tr('兩者都等同節點的 root。節點也可以在 agent 設定裡拒收。', 'Both amount to root on the node. A node can also refuse them in its agent settings.')),
    onSubmit: async (v) => {
      const list = ['docker', 'sudo'].filter((k) => v[k]);
      await api('PUT', `${base}/host-groups`, { host_groups: list });
      await refresh();
      toast(tr('已更新主機群組', 'Host groups updated'));
    },
  });

  const password = makeForm({
    columns: 1,
    fields: [{ name: 'password', label: tr('新的機器密碼', 'New machine password'), type: 'password', autocomplete: 'new-password' }],
    submitText: tr('重設密碼', 'Reset password'),
    extra: h('p', { class: 'muted small' }, tr('只改節點上的密碼，不動他的 portal 帳號。要兩邊一起改，請 system admin 在「portal 帳號」頁重設，或請他自己在個人設定改。',
      'Changes only the password on the nodes, not their portal account. For both at once, the system admin resets it on the "Portal accounts" page, or they change it themselves in their settings.')),
    onSubmit: async (v, form) => {
      await api('PUT', `${base}/password`, { password: v.password });
      form.reset();
      toast(tr('已重設密碼；節點下一次同步後生效', 'Password reset; it takes effect at the next sync of the nodes'));
    },
  });

  const accounts = isSys() && u.account_id ? await api('GET', '/accounts').catch(() => []) : [];
  const boundTo = u.account_id ? (accounts.find((a) => a.id === u.account_id)?.login ?? `#${u.account_id}`) : null;
  const unbind = u.account_id ? h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
    title: tr('解除綁定？', 'Unlink?'), message: tr('解除後，這個 user 不能用 portal 改密碼與公鑰，直到重新綁定。', 'Once unlinked, this user cannot change password or public keys through the portal until linked again.'),
    confirmText: tr('解除', 'Unlink'),
    onConfirm: () => act(() => api('PUT', `${base}/account`, { login: null }), tr('已解除綁定', 'Unlinked')),
  }) }, tr('解除綁定', 'Unlink')) : null;
  const account = makeForm({
    columns: 1,
    fields: [{ name: 'login', label: u.account_id ? tr('改綁到', 'Link instead to') : tr('綁定到 portal 帳號', 'Link to portal account'), placeholder: 'login' }],
    submitText: tr('綁定', 'Link'),
    onSubmit: async (v) => {
      if (!v.login) throw new Error(tr('請輸入 portal 帳號', 'Enter a portal account'));
      await api('PUT', `${base}/account`, { login: v.login });
      await refresh();
      toast(tr('已綁定', 'Linked'));
    },
  });

  // A server or GPU for this person alone goes to their own group (DESIGN §11.2).
  const own = (await api('GET', `/teams/${teamId}/groups`).catch(() => [])).find((g) => g.kind === 'user' && g.name === u.username);
  const claims = own ? await groupPlansPanel(own, t, true) : null;

  return h('div', { class: 'page' }, head,
    panel(tr('基本資料', 'Profile'), { sub: boundTo ? tr(`portal 帳號 ${boundTo}`, `portal account ${boundTo}`) : tr('尚未綁定 portal 帳號', 'Not linked to a portal account') }, profile),
    claims,
    h('div', { class: 'grid2' },
      panel(tr('主機群組', 'Host groups'), { sub: tr('預設：沒有自己設定的機器都照這裡', 'The default: every machine without a list of its own goes by this') }, host,
        await ownMachinesOf(t, u)),
      h('div', { class: 'stack' }, panel(tr('密碼', 'Password'), { sub: u.password_changed_at ? tr(`上次變更 ${fmtTime(u.password_changed_at)}`, `Last changed ${fmtTime(u.password_changed_at)}`) : null }, password),
        panel(tr('portal 帳號', 'Portal account'), { sub: boundTo ? tr(`目前綁定 ${boundTo}`, `Linked to ${boundTo}`) : tr('尚未綁定', 'Not linked'), actions: unbind }, account))),
    sshKeysPanel(tr('SSH 公鑰', 'SSH public keys'), keys, `${base}/ssh-keys`),
    homePanel(t, u, base),
    panel(tr('刪除 user', 'Delete user'), null, h('div', { class: 'spread' },
      h('p', { class: 'muted' }, tr('連同他的 user group 一起刪除。名下還有存放區時要先轉移或封存；NAS 上還有他的檔案（家目錄也算）時要先搬走或改給別人。只是不讓他登入的話，鎖定就好。',
        'Deletes the user together with their user group. Volumes they own must first be transferred or archived, and files of theirs on the NAS (home folder included) moved away or given to somebody else. To only keep them from logging in, lock them.')),
      h('button', { class: 'danger', type: 'button', onclick: () => confirmAction({
        title: tr(`刪除 ${u.username}？`, `Delete ${u.username}?`), message: tr('節點下一次同步時帳號會消失，它的 uid 之後會再分配給新使用者，所以 NAS 上還有屬於它的檔案時會拒絕刪除（用量每 5 分鐘左右讀一次）。', 'The account disappears at the next sync of the nodes and its uid goes to a new user later, so it is refused while files on the NAS still belong to it (usage is read about every 5 minutes).'),
        confirmText: tr('刪除', 'Delete'), typed: u.username,
        onConfirm: async () => {
          await api('DELETE', base);
          toast(tr(`已刪除 ${u.username}`, `Deleted ${u.username}`));
          go(`/teams/${teamId}/users`);
        },
      }) }, tr('刪除 user', 'Delete user')))));
}

// ---- group -----------------------------------------------------------------------------

async function pageGroup(id) {
  return projectPage({ g: await api('GET', `/groups/${id}`) });
}

async function pageDraft(id) {
  return projectPage({ d: await api('GET', `/drafts/${id}`) });
}

/**
 * A project, as a draft (DESIGN §2.9) or as the project group it became: one page for both,
 * so it looks the same before and after. What only a group has (gid, usage, GPUs, admins)
 * shows once it is one. A person's own group uses the same page.
 */
async function projectPage({ g, d }) {
  const p = g || d;
  const t = await team(p.team_id);
  const admin = teamAdmin(t);
  const isUserGroup = !!g && g.kind === 'user';
  const isEveryone = !!g && g.kind === 'everyone';
  const owner = d ? d.may.edit : admin || me.owner_of.includes(g.id);
  const manager = d ? d.may.edit : owner || me.admin_of.includes(g.id);
  // Asked into a private group they are not in yet (DESIGN §2.4): what it is and who is in
  // it, not what only its people see.
  const mine = g ? myUserIn(g.team_id) : null;
  const onlyAsked = !!g && g.visibility === 'private' && !!mine && (g.invited || []).includes(mine.username) && !manager;
  const [users, volumes, usage, storages] = await Promise.all([
    api('GET', `/teams/${t.id}/users`).catch(() => []),
    g ? api('GET', `/groups/${g.id}/volumes`).catch((e) => { if (onlyAsked) return null; throw e; }) : null,
    g ? api('GET', `/groups/${g.id}/usage`).catch(() => null) : null,
    g ? api('GET', `/teams/${t.id}/storages`).catch(() => []) : null,
  ]);
  const dl = 'dl-project-users';
  const fullNames = new Map(users.map((u) => [u.username, u.full_name]));
  const who = (name) => personLabel(name, fullNames.get(name));
  const badges = d ? [draftBadge(d)]
    : [isUserGroup ? badge('user group') : isEveryone ? badge(tr('team-everyone：所有人', 'team-everyone: everybody'), 'ok')
      : badge(g.parent_id ? tr('子群組', 'subgroup') : tr('專案', 'project'), 'accent'), statusBadge(g),
      owner ? badge(tr('你可以管理', 'you manage it'), 'accent') : manager ? badge(tr('你是 admin', 'you are admin'), 'accent')
        : g && (me.plans_of || []).includes(g.id) ? badge(tr('你可以申請計畫', 'you may ask for plans'), 'accent') : null];
  const out = [
    h('datalist', { id: dl }, users.map((u) => h('option', { value: u.username }, u.full_name || ''))),
    pageHead(groupLabel(p), { crumbs: [link(`/teams/${t.id}`, t.name), link(`/teams/${t.id}/groups`, tr('專案群組', 'Project groups'))],
      sub: [mono(p.name), g ? ` · gid ${g.gid}` : null, isEveryone ? tr(' · owner root', ' · owner root') : (p.owner ? tr(` · ${who(p.owner)} 的專案`, ` · ${who(p.owner)}'s project`) : null),
        g && g.parent_id ? [' · ', g.parent ? [tr('子群組，屬於 ', 'subgroup of '), link(`/groups/${g.parent.id}`, groupLabel(g.parent))] : tr('子群組', 'subgroup')] : null],
      actions: badges }),
  ];
  if (d) out.push(...draftNotices(d));
  const actions = d ? draftActions(d, t) : groupActions(g, t, admin);
  // The groups that may go below or above this one (DESIGN §2.12): the server decides, this
  // only keeps the lists short. Going below a group takes its owner and a manager above.
  const others = g && g.kind === 'normal' && manager
    ? (await api('GET', `/teams/${t.id}/groups${admin ? '' : '?mine=1'}`).catch(() => [])).filter((x) => x.kind === 'normal' && x.status === 'active' && x.id !== g.id)
    : [];
  const above = new Set();
  for (let x = g; x && x.parent_id && !above.has(x.parent_id); x = others.find((y) => y.id === x.parent_id)) above.add(x.parent_id);
  const joinable = others.filter((x) => x.parent_id !== g.id && !above.has(x.id) && (admin || me.owner_of.includes(x.id)));
  if (g && g.kind === 'normal' && manager && g.status === 'active') {
    if (joinable.length) actions.unshift(h('button', { type: 'button', onclick: () => joinDialog(g, joinable) }, tr('加入現有群組', 'Add an existing group')));
    actions.unshift(h('button', { type: 'button', onclick: () => subgroupDialog(g, t) }, tr('新增子群組', 'Add subgroup')));
  }
  if (actions.length) out.push(h('div', { class: 'row' }, ...actions));
  out.push(h('div', { class: 'grid2' }, projectSettings({ g, d, t, admin, owner, who }), projectMembers({ g, d, t, manager, dl, who })));
  // Who manages a special group nobody changes (DESIGN §2.4).
  if (g && g.kind === 'normal' && (g.subgroups || []).length) out.push(projectSubgroups({ g, users, manager }));
  if (g && g.kind === 'normal') {
    // A subgroup's owner is given by whoever manages the group above it (DESIGN §2.12).
    const aboveManager = !!g.parent_id && (me.owner_of.includes(g.parent_id) || me.admin_of.includes(g.parent_id));
    // Where it may go: below a group one manages, or a team admin anywhere; its own subgroups
    // never. The group above now stays on the list, so the form shows it.
    const places = others.filter((x) => x.parent_id !== g.id && (admin || x.id === g.parent_id || me.owner_of.includes(x.id) || me.admin_of.includes(x.id)));
    const memberEditor = (title, list, editable, path, sub) => panel(title, { sub },
      nameChips(list, editable, (next) => api('PUT', path, { users: next }), dl));
    const members = 'dl-project-members';
    out.push(h('datalist', { id: members }, g.members.map((u) => h('option', { value: u }))));
    out.push(h('div', { class: 'grid2' },
      memberEditor(tr('專案群組 admin', 'Project group admins'), g.admins, owner, `/groups/${g.id}/admins`, tr('可以管理成員', 'Can manage members')),
      panel(tr('可以申請計畫', 'May ask for plans'), { sub: tr('owner 與 admin 本來就可以；這裡另外讓成員代表專案申請、編輯、結束伺服器與 GPU 的計畫。只能選成員，離開專案就失去。',
        'The owner and admins may anyway; these members may also ask for the project\'s plans of servers and GPUs, and edit and end them. Members only; leaving takes it away.') },
      nameChips(g.planners || [], manager, (next) => api('PUT', `/groups/${g.id}/planners`, { users: next }), members)),
      admin || aboveManager ? panel('Owner', { sub: tr('owner 可以管理 admin 與存放區', 'The owner manages admins and volumes') }, makeForm({
        columns: 1,
        fields: [{ name: 'owner', label: tr('改成', 'Change to'), list: dl, value: g.owner ?? '',
          placeholder: admin ? tr('留空表示沒有 owner', 'Leave empty for no owner') : 'username' }],
        submitText: tr('變更', 'Change'),
        onSubmit: async (v) => {
          await api('PUT', `/groups/${g.id}/owner`, { user: v.owner || null });
          await loadMe();
          await refresh();
          toast(tr('已變更 owner', 'Owner changed'));
        },
      })) : h('div'),
      owner && (admin || g.parent_id || places.length) ? parentPanel(g, places) : null));
  }
  if (d || volumes) out.push(projectVolumes({ g, d, volumes, storages, manager }));
  if (usage) out.push(groupUsagePanel(g, t, usage));
  if (g) {
    const gpus = await groupPlansPanel(g, t, manager || plansFor(t, g.id)).catch((e) => { if (onlyAsked) return null; throw e; });
    if (gpus) out.push(gpus);
  }
  return h('div', { class: 'page' }, ...out);
}

/** A draft sent back, or one that cannot become a project as it stands. */
function draftNotices(d) {
  const out = [];
  if (d.status === 'rejected') {
    out.push(h('div', { class: 'notice warn' }, tr(`審核沒有通過${d.reason ? `：${d.reason}` : '。'}修改後可以再提交。`, `It was sent back${d.reason ? `: ${d.reason}` : '.'} Change it and submit it again.`)));
  }
  if (d.problems.length) {
    out.push(h('div', { class: 'notice warn' },
      h('strong', null, tr('現在還不能建立：', 'It cannot become a project as it stands:')),
      h('ul', null, d.problems.map((x) => {
        const v = d.volumes.find((y) => y.id === x.volume);
        return h('li', null, v ? `${v.path || v.name}：` : null, PROBLEM[x.code] || x.detail);
      })),
      d.may.decide ? h('div', { class: 'muted small' }, tr('可以直接在下面修改，或退回讓申請人修改。', 'Change it below, or send it back for whoever asked to change it.')) : null));
  }
  return out;
}

function draftActions(d, t) {
  const post = (what, done) => act(async () => {
    const r = await api('POST', `/drafts/${d.id}/${what}`, {});
    if (r && r.gid !== undefined) { await loadMe(); go(`/groups/${r.id}`); }
  }, done);
  return [
    notesButton([t]),
    d.may.submit ? h('button', { class: 'primary', type: 'button', disabled: d.problems.length > 0, onclick: () => post('submit', tr('已提交審核', 'Submitted for review')) }, tr('提交審核', 'Submit for review')) : null,
    d.may.create ? h('button', { class: 'primary', type: 'button', disabled: d.problems.length > 0, onclick: () => post('create', tr('已建立', 'Created')) }, tr('建立', 'Create')) : null,
    d.may.withdraw ? h('button', { type: 'button', onclick: () => post('withdraw', tr('已撤回，可以修改', 'Withdrawn; it can be changed')) }, tr('撤回修改', 'Withdraw to change')) : null,
    d.may.decide ? h('button', { class: 'primary', type: 'button', disabled: d.problems.length > 0, onclick: () => approveDialog(d) }, tr('同意', 'Approve')) : null,
    d.may.decide && d.status === 'submitted' ? h('button', { class: 'danger', type: 'button', onclick: () => rejectDialog(d) }, tr('退回', 'Send back')) : null,
    d.may.delete ? h('button', { class: 'ghost danger', type: 'button', onclick: () => confirmAction({
      title: tr(`刪除草稿 ${groupLabel(d)}？`, `Delete the draft ${groupLabel(d)}?`), confirmText: tr('刪除', 'Delete'),
      message: tr('草稿與它規劃的存放區都會刪除；NAS 上沒有任何東西要動。', 'The draft and the volumes it plans are deleted; nothing on the NAS is touched.'),
      onConfirm: async () => { await api('DELETE', `/drafts/${d.id}`); toast(tr('已刪除草稿', 'Draft deleted')); go('/'); },
    }) }, tr('刪除草稿', 'Delete draft')) : null,
  ].filter(Boolean);
}

function groupActions(g, t, admin) {
  if (!admin || g.kind !== 'normal') return [];
  return [h('button', { class: 'ghost danger', type: 'button', onclick: () => formDialog({
    title: tr(`刪除專案群組 ${g.name}？`, `Delete project group ${g.name}?`),
    intro: tr('名下還有未封存的存放區、還沒結束的 GPU 申請，或 NAS 上還有屬於它的檔案時，不能刪除（用量每 5 分鐘左右讀一次，封存的存放區不算）。節點下一次同步時群組會消失，它的 gid 之後會再分配給新專案。',
      'It cannot be deleted while it owns volumes that are not archived, has GPU requests that have not ended, or while files on the NAS still belong to it (usage is read about every 5 minutes; archived volumes do not count). The group disappears at the next sync of the nodes, and its gid will be given to a new project later.'),
    columns: 1, danger: true, submitText: tr('刪除', 'Delete'),
    fields: [
      { name: 'typed', label: tr(`輸入「${g.name}」確認`, `Type "${g.name}" to confirm`) },
      { name: 'force', label: tr('即使還有成員也刪除', 'Delete even if it still has members'), type: 'checkbox', value: false },
    ],
    onSubmit: async (v) => {
      if (v.typed !== g.name) throw new Error(tr('輸入的文字不符', 'The text does not match'));
      await api('DELETE', `/groups/${g.id}${v.force ? '?force=true' : ''}`);
      await loadMe();
      toast(tr(`已刪除 ${g.name}`, `Deleted ${g.name}`));
      go(`/teams/${t.id}/groups`);
    },
  }) }, tr('刪除專案群組', 'Delete project group'))];
}

/** One panel for what a project is: the fields each may change as a form, the rest as facts. */
function projectSettings({ g, d, t, admin, owner, who }) {
  const p = g || d;
  const isUserGroup = !!g && g.kind === 'user';
  const isEveryone = !!g && g.kind === 'everyone';
  const facts = [];
  const fact = (k, v) => facts.push(h('dt', null, k), h('dd', null, v));
  const fields = [];
  let save = null;
  const nameField = { name: 'display_name', label: tr('名稱', 'Name'), value: p.display_name, wide: true };
  const idField = { name: 'name', label: 'id', value: p.name, wide: true,
    hint: g ? tr('節點上的群組名稱；改了節點上的群組也會改名', 'The group name on the nodes; changing it renames the group on the nodes') : null };
  const visField = { name: 'visibility', label: tr('可見度', 'Visibility'), type: 'select', value: p.visibility, options: VIS_OPTIONS, wide: true, hint: g ? VIS_HINT : null };
  if (d) {
    if (d.may.edit) {
      fields.push(nameField, idField, visField, quotaField(d.quota), descriptionField(d.description));
      save = async (v) => {
        checkGroupId(v.name);
        await api('PATCH', `/drafts/${d.id}`, { display_name: v.display_name, name: v.name, visibility: v.visibility,
          quota: quotaBytes(v.quota || '0'), description: v.description || '' });
      };
    }
  } else if (isUserGroup) {
    fact(tr('種類', 'Kind'), tr(`${who(g.owner)} 的 user group`, `user group of ${who(g.owner)}`));
    const hint = tr('預設 100；0 = 不限。這個群組 gid 的所有檔案都算，包括 home 與舊資料夾；只在設定為計入 user group 的掛載點生效，只有 team admin 能改',
      'Default 100; 0 = no limit. Every file with this group\'s gid counts, home and old folders included; only on mount points set to count user groups; only a team admin changes it');
    if (admin) {
      fields.push(quotaField(g.quota || 0, hint));
      save = async (v) => api('PATCH', `/groups/${g.id}`, { quota: quotaBytes(v.quota || '0') });
    } else {
      fact(tr('容量上限', 'Quota'), [quotaText(g.quota), h('div', { class: 'muted small' }, hint)]);
    }
  } else if (admin) {
    if (isEveryone) fact(tr('種類', 'Kind'), EVERYONE_TEXT);
    fields.push(nameField, isEveryone ? null : idField, { name: 'gid', label: 'gid', type: 'number', value: g.gid, wide: true }, visField,
      quotaField(g.quota || 0, tr('這個專案在每個掛載點上最多能用多少；0 = 不限（改用掛載點給專案的預設）。掛載點上個別設定的優先',
        'How much the project may use on each mount point; 0 = no limit (the mount point\'s default for projects applies instead). What is set for it on a mount point goes first')),
      descriptionField(g.description));
    fields.splice(0, fields.length, ...fields.filter(Boolean));
    save = async (v) => {
      const patch = {};
      if ((v.description || '') !== (g.description || '')) patch.description = v.description || '';
      if (quotaBytes(v.quota || '0') !== (g.quota || 0)) patch.quota = quotaBytes(v.quota || '0');
      if (v.display_name !== (g.display_name || '')) patch.display_name = v.display_name;
      if (v.visibility !== g.visibility) patch.visibility = v.visibility;
      if (!isEveryone && v.name !== g.name) { checkGroupId(v.name); patch.name = v.name; }
      if (v.gid !== g.gid) patch.gid = v.gid;
      if (!Object.keys(patch).length) throw new Error(tr('沒有變更', 'No changes'));
      await api('PATCH', `/groups/${g.id}`, patch);
    };
  } else if (owner) {
    fields.push(nameField, visField, descriptionField(g.description));
    fact(tr('容量上限', 'Quota'), quotaText(g.quota));
    save = async (v) => api('PATCH', `/groups/${g.id}`, { display_name: v.display_name, visibility: v.visibility, description: v.description || '' });
  }
  if (!save) {
    if (isEveryone) fact(tr('種類', 'Kind'), EVERYONE_TEXT);
    if (!isUserGroup) fact(tr('可見度', 'Visibility'), VISIBILITY[p.visibility] ?? p.visibility);
    if (!isUserGroup) fact(tr('容量上限', 'Quota'), quotaText(p.quota));
    if (p.description) fact(tr('用途說明', 'What it is for'), h('div', { class: 'pre-wrap' }, p.description));
  }
  fact('Team', link(`/teams/${t.id}/groups`, t.name));
  return panel(tr('專案設定', 'Project settings'), null,
    h('dl', { class: 'facts' }, ...facts),
    save ? makeForm({ columns: 1, fields, onSubmit: async (v) => { await save(v); toast(tr('已儲存', 'Saved')); await refresh(); } }) : null);
}

/** Who is in it: the owner first. Joining takes the person's yes (DESIGN §2.4): the managers
 *  invite, those who may (team admins) also put people in directly; a draft's members are
 *  invited once it is made. Nobody changes who is in a special group: team-everyone has
 *  everybody of the team, kept so by the portal, and a user group nobody but its user. */
function projectMembers({ g, d, t, manager, dl, who }) {
  const everyone = !!g && g.kind === 'everyone';
  const ownerName = (g || d).owner;
  const list = d ? [d.owner, ...d.members] : g.members;
  const normal = !!g && g.kind === 'normal';
  const forces = normal && !!t && can(t, 'groups.add_members');
  const editable = d ? d.may.edit : manager && normal;
  const removeMember = (name) => confirmAction({
    title: tr(`把 ${name} 移出「${groupLabel(g)}」？`, `Take ${name} out of "${groupLabel(g)}"?`), confirmText: tr('移出', 'Take out'),
    message: tr('立即生效：對方在各伺服器上運行中的個人容器會馬上重啟，之後就碰不到這個群組的檔案。', 'At once: their running personal containers on the servers restart right away, and the group\'s files are out of their reach from then on.'),
    onConfirm: () => act(() => api('PUT', `/groups/${g.id}/members`, { users: g.members.filter((x) => x !== name) }), tr(`已移除 ${name}`, `Removed ${name}`)),
  });
  const chips = h('div', { class: 'chips' }, list.length ? list.map((name) => {
    const fixed = d && name === d.owner;
    return h('span', { class: 'chip' + (editable && !fixed ? '' : ' static') }, name,
      name === ownerName ? h('span', { class: 'muted small' }, ' owner') : null,
      editable && !fixed ? h('button', { type: 'button', title: tr('移除', 'Remove'), onclick: () => (d
        ? act(() => api('PUT', `/drafts/${d.id}/members`, { users: d.members.filter((x) => x !== name) }), tr(`已移除 ${name}`, `Removed ${name}`))
        : removeMember(name)) }, '×') : null);
  }) : h('span', { class: 'muted' }, tr('（沒有人）', '(nobody)')));
  const n = list.length;
  if (everyone) {
    return panel(tr('成員', 'Members'), {
      sub: tr(`team 裡每個人（${n} 人）：新的 user 自動加入，不能手動加減。`,
        `Everybody of the team (${n}): new users join on their own, and nobody is added or taken out by hand.`),
    }, h('details', null, h('summary', null, tr('列出所有人', 'List them all')), chips));
  }
  if (g && g.kind === 'user') {
    return panel(tr('成員', 'Members'), {
      sub: tr(`只有 ${who(g.owner)} 自己，不能加入其他人；要和別人一起用，請建專案群組。`,
        `Only ${who(g.owner)}; nobody else is added. To share with others, create a project group.`),
    }, h('div', { class: 'chips' }, [g.owner, ...list.filter((x) => x !== g.owner)].map((name) => h('span', { class: 'chip static' }, name))));
  }
  if (d) {
    const add = editable ? inlineAdd({ placeholder: 'username', list: dl, label: tr('加入 user', 'Add user'),
      onAdd: (name) => act(() => api('PUT', `/drafts/${d.id}/members`, { users: [...d.members, name] }), tr(`已加入 ${name}`, `Added ${name}`)) }) : null;
    return panel(tr('成員', 'Members'), {
      sub: tr(`${n} 人；建立後主人以外的人會收到邀請，接受才成為成員`, `${n} ${n === 1 ? 'person' : 'people'}; once it is made, everybody but the owner is invited and joins on accepting`),
    }, chips, add);
  }
  // Asked in, not yet answered; whoever manages the members may take an invitation back.
  const invited = g.invited || [];
  const mine = myUserIn(g.team_id);
  const askedMe = !!mine && invited.includes(mine.username);
  const inviting = manager || forces;
  const invitedChips = invited.length ? h('div', { class: 'stack' },
    h('div', { class: 'muted small' }, tr('邀請中（還沒回覆）：', 'Invited, not yet answered:')),
    h('div', { class: 'chips' }, invited.map((name) => h('span', { class: 'chip' + (inviting ? '' : ' static') }, name,
      inviting ? h('button', { type: 'button', title: tr('撤回邀請', 'Take the invitation back'),
        onclick: () => act(() => api('DELETE', `/groups/${g.id}/invitations/${encodeURIComponent(name)}`), tr(`已撤回 ${name} 的邀請`, `Took back the invitation of ${name}`)) }, '×') : null)))) : null;
  const invite = inviting ? inlineAdd({ placeholder: 'username', list: dl, label: tr('邀請 user', 'Invite user'), buttonText: tr('邀請', 'Invite'),
    onAdd: (name) => act(() => api('POST', `/groups/${g.id}/invitations`, { users: [name] }), tr(`已邀請 ${name}：對方接受後加入`, `Invited ${name}: they join once they accept`)) }) : null;
  const force = forces ? inlineAdd({ placeholder: tr('username（不經邀請）', 'username (no invitation)'), list: dl, label: tr('直接加入', 'Add directly'), buttonText: tr('直接加入', 'Add directly'),
    onAdd: (name) => confirmAction({
      title: tr(`不經同意把 ${name} 加進「${groupLabel(g)}」？`, `Put ${name} in "${groupLabel(g)}" without asking?`), confirmText: tr('直接加入', 'Add directly'),
      message: tr('一般請用邀請。直接加入不必對方同意；對方在各伺服器上運行中的個人容器會在 5 分鐘後重啟。', 'Inviting is the usual way. Adding directly does not ask them; their running personal containers on the servers restart in 5 minutes.'),
      onConfirm: () => act(() => api('PUT', `/groups/${g.id}/members`, { users: [...g.members, name] }), tr(`已加入 ${name}`, `Added ${name}`)),
    }) }) : null;
  const answer = askedMe ? h('div', { class: 'row' },
    h('span', null, tr('你被邀請加入這個專案群組。', 'You are invited to this project group.')),
    h('button', { class: 'small primary', type: 'button', onclick: () => acceptInvitation(g.id, groupLabel(g)) }, tr('接受', 'Accept')),
    h('button', { class: 'small', type: 'button', onclick: () => declineInvitation(g.id, groupLabel(g)) }, tr('拒絕', 'Decline'))) : null;
  // Whoever is in a subgroup is in this group too, on the nodes as well (DESIGN §2.12).
  const via = (g.all_members || []).filter((x) => !list.includes(x));
  const viaChips = via.length ? h('div', { class: 'stack' },
    h('div', { class: 'muted small' }, tr(`經由子群組（${via.length} 人，在子群組裡加減）：`, `Through subgroups (${via.length}; added and taken out there):`)),
    h('div', { class: 'chips' }, via.map((name) => h('span', { class: 'chip static' }, name)))) : null;
  return panel(tr('成員', 'Members'), {
    sub: via.length
      ? tr(`${n} 人，加上經由子群組的 ${via.length} 人，都是節點上這個群組的成員。加入要對方接受邀請`,
        `${n} ${n === 1 ? 'member' : 'members'}, and ${via.length} through subgroups, all of them members of this group on the nodes. People join by accepting an invitation`)
      : tr(`${n} 人；節點上這個群組的成員。加入要對方接受邀請`, `${n} ${n === 1 ? 'member' : 'members'}; members of this group on the nodes. People join by accepting an invitation`),
  }, answer, chips, viaChips, invitedChips, invite, force);
}

/** The subgroups one level down (DESIGN §2.12): their people are in this group too, their own
 *  volumes only theirs. */
function projectSubgroups({ g, users, manager }) {
  const byId = new Map(users.map((u) => [u.id, personLabel(u.username, u.full_name)]));
  // Leaving takes either side: whoever manages this group takes a subgroup out.
  const takeOut = (x) => confirmAction({
    title: tr(`把「${groupLabel(x)}」移出「${groupLabel(g)}」？`, `Take "${groupLabel(x)}" out of "${groupLabel(g)}"?`), confirmText: tr('移出', 'Take out'),
    message: tr(`它會回到最上層，成員不再經由它算「${groupLabel(g)}」的成員，運行中的個人容器會立刻重啟。它還有存放區在「${groupLabel(g)}」的私密存放區底下時不能移出。`,
      `It goes back to the top level; its members no longer count as members of "${groupLabel(g)}" through it, and their running personal containers restart at once. Refused while it has volumes below a private volume of "${groupLabel(g)}".`),
    onConfirm: () => act(async () => { await api('PUT', `/groups/${x.id}/parent`, { parent: null }); await loadMe(); }, tr(`已移出 ${x.name}`, `Took ${x.name} out`)),
  });
  const rows = g.subgroups.map((x) => rowLink(`/groups/${x.id}`,
    h('td', null, x.display_name ? [link(`/groups/${x.id}`, x.display_name), h('div', { class: 'muted small' }, mono(x.name))] : link(`/groups/${x.id}`, mono(x.name))),
    h('td', null, x.owner_user_id ? byId.get(x.owner_user_id) ?? `#${x.owner_user_id}` : h('span', { class: 'faint' }, '—')),
    h('td', null, statusBadge(x), x.visibility === 'private' ? [' ', privateBadge()] : null),
    h('td', { class: 'actions' }, manager ? h('button', { class: 'small ghost', type: 'button', onclick: (ev) => { ev.stopPropagation(); takeOut(x); } }, tr('移出', 'Take out')) : null)));
  return panel(tr('子群組', 'Subgroups'), {
    flush: true,
    sub: tr(`子群組的成員也是「${groupLabel(g)}」的成員，進得去它的存放區；子群組自己的存放區，只有那個子群組的人進得去。`,
      `Whoever is in a subgroup is in "${groupLabel(g)}" too and gets into its volumes; a subgroup's own volumes are for its own people only.`),
  }, table([tr('子群組', 'Subgroup'), 'Owner', tr('狀態', 'Status'), ''], rows));
}

/** Puts an existing group below `g`: one the asker owns, as going below takes both sides. */
function joinDialog(g, groups) {
  formDialog({
    title: tr(`把現有群組加到「${groupLabel(g)}」底下`, `Put an existing group below "${groupLabel(g)}"`),
    intro: tr(`要兩邊都有權限：那個群組的 owner，加上「${groupLabel(g)}」的 owner 或 admin。加入後，它的成員也是「${groupLabel(g)}」的成員，不用另外同意，運行中的個人容器和直接加入一樣 5 分鐘後重啟；「${groupLabel(g)}」的 owner 與 admin 對它有 owner 的權限。`,
      `It takes both sides: the owner of that group, and an owner or admin of "${groupLabel(g)}". Once below, its members are members of "${groupLabel(g)}" too without being asked, and their running personal containers restart in 5 minutes as when added directly; the owner and admins of "${groupLabel(g)}" do for it what its owner does.`),
    columns: 1, submitText: tr('加入', 'Add'),
    fields: [{ name: 'group', label: tr('群組', 'Group'), type: 'select', wide: true,
      options: groups.map((x) => [String(x.id), `${groupLabel(x)}（${x.name}）${x.parent_id ? tr('，現在在別的群組底下', ', now below another group') : ''}`]) }],
    onSubmit: async (v) => {
      await api('PUT', `/groups/${v.group}/parent`, { parent: g.id });
      await loadMe();
      await refresh();
      toast(tr('已加到底下', 'Put below'));
    },
  });
}

/** Makes a subgroup of `g`: whoever manages `g` may, and it is not reviewed (DESIGN §2.12). */
function subgroupDialog(g, t) {
  const fields = GROUP_NAME_FIELDS.map((f) => (f.name === 'visibility' ? { ...f, value: g.visibility } : f));
  const dlg = formDialog({
    title: tr(`在「${groupLabel(g)}」底下新增子群組`, `Add a subgroup to "${groupLabel(g)}"`),
    intro: tr(`子群組的成員也會是「${groupLabel(g)}」的成員：節點上「${g.name}」會列出他們，「${groupLabel(g)}」的存放區他們進得去。子群組自己的存放區，只有子群組的成員進得去，其他子群組的人進不去。你會成為它的 owner 和第一個成員；「${groupLabel(g)}」的 owner 與 admin 也能管理它。不用審核。`,
      `Whoever is in the subgroup is in "${groupLabel(g)}" too: on the nodes "${g.name}" lists them, and they get into the volumes of "${groupLabel(g)}". The subgroup's own volumes are for its members only; other subgroups do not get in. You become its owner and first member; the owner and admins of "${groupLabel(g)}" manage it as well. It is not reviewed.`),
    fields: [...fields, descriptionField()], columns: 1, submitText: tr('建立', 'Create'),
    onSubmit: async (v) => {
      checkGroupId(v.name);
      const made = await api('POST', `/teams/${t.id}/groups`, { name: v.name, display_name: v.display_name, visibility: v.visibility,
        description: v.description || '', parent: g.id });
      await loadMe();
      toast(tr(`已建立子群組 ${made.name}`, `Created the subgroup ${made.name}`));
      go(`/groups/${made.id}`);
    },
  });
  autoId(dlg.querySelector('form'));
}

/** Its owner puts a project group below one they manage, or at the top; team admins below any
 *  (DESIGN §2.12). */
function parentPanel(g, groups) {
  const options = [['', tr('（最上層，不是子群組）', '(top level, not a subgroup)')],
    ...groups.filter((x) => x.kind === 'normal' && x.id !== g.id && x.status === 'active').map((x) => [String(x.id), `${groupLabel(x)}（${x.name}）`])];
  return panel(tr('上層群組', 'Group above'), {
    sub: tr('放到別的專案群組底下，成員就也算那個群組的成員。要兩邊都有權限：這個群組的 owner，加上那個群組的 owner 或 admin；移回最上層只要一邊。會讓某個存放區走不到時不能移。',
      'Below another project group, its members count as members of that one too. It takes both sides: the owner of this group, and an owner or admin of that one; back to the top takes either. Refused while a volume would become unreachable.'),
  }, makeForm({
    columns: 1,
    fields: [{ name: 'parent', label: tr('改成', 'Change to'), type: 'select', value: g.parent_id ? String(g.parent_id) : '', options }],
    submitText: tr('變更', 'Change'),
    onSubmit: async (v) => {
      await api('PUT', `/groups/${g.id}/parent`, { parent: v.parent ? Number(v.parent) : null });
      await loadMe();
      await refresh();
      toast(tr('已變更上層群組', 'Group above changed'));
    },
  }));
}

/** The volumes: a draft's planned ones, a group's real ones; the same way to add one. */
function projectVolumes({ g, d, volumes, storages, manager }) {
  if (d) {
    const byVolume = new Map(d.problems.filter((x) => x.volume != null).map((x) => [x.volume, x]));
    const rows = d.volumes.map((v) => {
      const problem = byVolume.get(v.id);
      return h('tr', null,
        h('td', null, v.storage ? mono(`${v.storage.name}:/${v.path || v.name}`) : mono(v.name)),
        h('td', null, v.template === '' ? h('span', { class: 'faint' }, tr('不用', 'none')) : v.template ? mono(v.template) : h('span', { class: 'faint' }, tr('位置的預設', 'the place\'s default'))),
        h('td', null, problem ? badge(PROBLEM[problem.code] || problem.detail, 'danger') : badge(tr('可以建立', 'fine'), 'ok')),
        h('td', { class: 'actions' }, d.may.edit ? [
          h('button', { class: 'small', type: 'button', onclick: () => formDialog({
            title: tr('改名', 'Rename'), columns: 1, submitText: tr('改名', 'Rename'),
            fields: [{ name: 'name', label: tr('名稱', 'Name'), value: v.name, required: true, wide: true }],
            onSubmit: async (f) => { await api('PATCH', `/drafts/${d.id}/volumes/${v.id}`, { name: f.name }); await refresh(); },
          }) }, tr('改名', 'Rename')),
          h('button', { class: 'small danger', type: 'button', onclick: () => act(() => api('DELETE', `/drafts/${d.id}/volumes/${v.id}`), tr('已移除', 'Removed')) }, tr('移除', 'Remove'))] : null));
    });
    const add = d.may.edit ? h('button', { class: 'primary', type: 'button', onclick: () => { placing = { draft: d }; go('/browse'); } }, tr('規劃存放區', 'Plan a volume')) : null;
    return panel(tr('存放區', 'Volumes'), { flush: true, actions: add, sub: tr('專案建立時一起建立', 'Made together with the project') },
      table([tr('位置', 'Where'), tr('模板', 'Template'), tr('狀態', 'Status'), ''], rows, tr('還沒有規劃存放區。', 'No volumes planned yet.')));
  }
  const add = manager ? [h('button', { class: 'primary', type: 'button', onclick: () => { placing = { group: g }; go('/browse'); } }, tr('建立存放區', 'Create volume'))] : null;
  return volumesPanel({ g, volumes, storages, add });
}

// Volumes as a tree: each under its parent; one whose parent is not in the list (another
// group's, on a group's page) starts its own branch with its full path.
function volumeTree(volumes, { showArchived, storages, groupName, names }) {
  const byId = new Map(volumes.map((v) => [v.id, v]));
  const kids = new Map();
  const roots = [];
  for (const v of volumes) {
    if (v.parent_id && byId.has(v.parent_id)) {
      if (!kids.has(v.parent_id)) kids.set(v.parent_id, []);
      kids.get(v.parent_id).push(v);
    } else roots.push(v);
  }
  // Which storage it is goes without saying when they are all in one.
  const sName = storages && new Set(volumes.map((v) => v.storage_id)).size > 1 ? new Map(storages.map((s) => [s.id, s.name])) : null;
  const sById = storages ? new Map(storages.map((s) => [s.id, s])) : null;
  const atServers = storages && storages.some((s) => s.server_path);
  const rows = [];
  const walk = (v, depth) => {
    if (v.archived_at && !showArchived) return;
    const name = mono(depth || names ? v.name : v.path);
    rows.push((v.enters === false ? closedRow : (...cells) => rowLink(`/volumes/${v.id}`, ...cells))(
      h('td', { class: 'name', vars: { '--depth': depth } },
        depth ? h('span', { class: 'twig' }, '└') : null,
        v.enters === false ? closedName(name) : link(`/volumes/${v.id}`, name)),
      sName ? h('td', null, sName.get(v.storage_id) ?? `#${v.storage_id}`) : null,
      atServers ? h('td', { class: 'small muted' }, serverPath(sById.get(v.storage_id), v.path) ? [mono(serverPath(sById.get(v.storage_id), v.path)), ' ', copyButton(serverPath(sById.get(v.storage_id), v.path))] : '—') : null,
      groupName ? h('td', null, v.group_id ? groupName.get(v.group_id) ?? `#${v.group_id}` : '—') : null,
      h('td', null, h('span', { class: 'access' }, accessLine(v))),
      h('td', null, v.archived_at ? badge(tr('已封存', 'archived'), 'danger') : null)));
    for (const c of kids.get(v.id) || []) walk(c, depth + 1);
  };
  for (const r of roots) walk(r, 0);
  const heads = [names ? tr('名稱', 'Name') : tr('路徑', 'Path'), sName ? 'Storage' : null, atServers ? tr('伺服器上的位置', 'On the servers') : null, groupName ? tr('專案群組', 'Project group') : null, tr('權限', 'Access'), ''];
  return h('div', { class: 'tree' }, table(heads.filter((x) => x !== null), rows, tr('還沒有存放區。', 'No volumes yet.')));
}

// ---- browsing volumes (DESIGN §10.9) -----------------------------------------------------

const ACCESS_BADGE = { rw: [MODE.rw, 'ok'], ro: [MODE.ro, 'warn'], none: [tr('無權限', 'no access'), ''] };
// A volume the machines would not let me into: its name shows, its page and what is
// below it do not (DESIGN §10.9).
const closedRow = (...cells) => h('tr', null, ...cells);
const closedName = (name) => h('span', { title: tr('這個存放區不讓專案群組以外的人進入，所以看不到它的內容與下層', 'This volume lets nobody outside its project group in, so what is in and below it is not shown') }, name);
const accessBadge = (a) => badge(tr(`我：${ACCESS_BADGE[a][0]}`, `me: ${ACCESS_BADGE[a][0]}`), ACCESS_BADGE[a][1]);

function copyButton(text) {
  return h('button', { class: 'ghost small', type: 'button', title: tr('複製', 'Copy'), onclick: async (ev) => {
    ev.stopPropagation();
    try { await navigator.clipboard.writeText(text); toast(tr('已複製', 'Copied')); } catch { toast(tr('複製不了，請手動選取', 'Could not copy; select it by hand'), 'error'); }
  } }, tr('複製', 'Copy'));
}

// Sections of a page behind tabs; the open one is remembered per page while the app is open.
const openTab = new Map();
function tabbed(key, tabs) {
  const shown = tabs.filter(([, , body]) => body.some(Boolean));
  if (shown.length <= 1) return h('div', { class: 'stack' }, ...(shown[0] ? shown[0][2] : []));
  const body = h('div', { class: 'stack' });
  const nav = h('div', { class: 'tabs' });
  const show = (id) => {
    const tab = shown.find(([x]) => x === id) || shown[0];
    openTab.set(key, tab[0]);
    nav.replaceChildren(...shown.map(([x, label]) => h('button', { type: 'button', class: x === tab[0] ? 'tab active' : 'tab', onclick: () => show(x) }, label)));
    body.replaceChildren(...tab[2].filter(Boolean));
  };
  show(openTab.get(key));
  return h('div', { class: 'stack' }, nav, body);
}

// Somebody pressed "create a volume" on a project's page, "plan a volume" on a draft's, or
// "move" on a volume's: `{ group }`, `{ draft }` or `{ moving: volume, group }`, for when they
// have walked to the place, level by level, and press the button there. All ways go to the
// same place the same way (DESIGN §2.9, §10.4).
let placing = null;

/** Moves a volume below `parent` (null: directly in the storage), maybe under another name. */
function moveVolumeDialog(m, { storage, parent }) {
  const where = placeLabel({ storage, volume: parent });
  formDialog({
    title: tr(`把 ${m.name} 移到 ${where}`, `Move ${m.name} to ${where}`), columns: 1, submitText: tr('移到這裡', 'Move here'),
    intro: tr(`從 ${storage.name}:/${m.path} 移到 ${where}<名稱>，底下的存放區跟著搬。在 NAS 上只是改名，不複製，多大都是一瞬間。正在用舊路徑的程式和寫死路徑的腳本要跟著改。`,
      `From ${storage.name}:/${m.path} to ${where}<name>, with the volumes below it. On the NAS this is a rename, nothing is copied, so size does not matter. Programs using the old path, and scripts that spell it out, have to follow.`),
    fields: [{ name: 'name', label: tr('名稱', 'Name'), value: m.name, required: true, hint: tr('這一層已經有同名的就換一個', 'Take another one if this level has that name already') }],
    onSubmit: async (f) => {
      const job = await api('POST', `/volumes/${m.id}/rename`, { parent: parent ? parent.id : null, name: f.name });
      placing = null;
      go(`/volumes/${m.id}`);
      followJob(m, job, { done: async () => { toast(tr(`已移到 ${job.target}`, `Moved to ${job.target}`)); await refresh(); } });
    },
  });
}

/**
 * One level of a storage, a page at a time: what is directly in the storage (`parent` null)
 * or below a volume. Typing searches through everything below instead.
 */
function levelPanel({ t, storage, parent, groups, templates, canCreate }) {
  const PAGE = 50;
  const state = { q: '', mine: false, archived: false, items: [], total: 0 };
  const list = h('div');
  const count = h('span', { class: 'muted small' });
  const search = h('input', { type: 'search', placeholder: parent ? tr(`搜尋 ${parent.name} 底下…`, `Search below ${parent.name}…`) : tr(`搜尋 ${storage.name}…`, `Search ${storage.name}…`), 'aria-label': tr('搜尋', 'Search') });
  const mine = h('input', { type: 'checkbox' });
  const archived = h('input', { type: 'checkbox' });
  let seq = 0;
  const load = async (more) => {
    const mySeq = ++seq;
    const args = new URLSearchParams({ limit: PAGE, offset: more ? state.items.length : 0 });
    if (parent) args.set('parent', parent.id);
    if (state.q) args.set('q', state.q);
    if (state.mine) args.set('mine', '1');
    if (state.archived) args.set('archived', '1');
    let page;
    try { page = await api('GET', `/storages/${storage.id}/volumes?${args}`); } catch (e) { return list.replaceChildren(h('p', { class: 'empty' }, describe(e))); }
    if (mySeq !== seq) return; // a newer search is on its way
    state.items = more ? state.items.concat(page.items) : page.items;
    state.total = page.total;
    draw();
  };
  const star = (v) => h('button', { class: 'ghost small', type: 'button', title: v.pinned ? tr('取消釘選', 'Unpin') : tr('釘選到總覽', 'Pin to the overview'), onclick: async (ev) => {
    ev.stopPropagation();
    try { await api(v.pinned ? 'DELETE' : 'PUT', `/volumes/${v.id}/pin`); v.pinned = !v.pinned; draw(); } catch (e) { toast(describe(e), 'error'); }
  } }, v.pinned ? '★' : '☆');
  const draw = () => {
    const searching = !!state.q;
    const rows = state.items.map((v) => {
      const name = mono(searching ? v.path : v.name);
      const open = v.enters !== false;
      return (open ? (...cells) => rowLink(`/volumes/${v.id}`, ...cells) : closedRow)(
        h('td', null, open ? link(`/volumes/${v.id}`, name) : closedName(name), v.archived_at ? [' ', badge(tr('已封存', 'archived'), 'danger')] : null),
        h('td', null, v.group_hidden ? h('span', { class: 'muted' }, tr('其他專案', 'Other project')) : v.group_label || '—'),
        h('td', null, v.archived_at ? '—' : badge(ACCESS_BADGE[v.access][0], ACCESS_BADGE[v.access][1])),
        h('td', { class: 'num' }, v.child_count || ''),
        h('td', { class: 'actions' }, open ? star(v) : null));
    });
    const empty = searching || state.mine ? tr('沒有符合的存放區。', 'No volumes match.') : tr('這一層還沒有存放區。', 'Nothing at this level yet.');
    list.replaceChildren(...[table([searching ? tr('路徑', 'Path') : tr('名稱', 'Name'), tr('專案群組', 'Project group'), tr('我的權限', 'My access'), tr('下層', 'Below'), ''], rows, empty),
      state.items.length < state.total ? h('div', { class: 'panel-foot' }, h('button', { type: 'button', onclick: () => load(true) }, tr(`載入更多（還有 ${state.total - state.items.length} 個）`, `Load more (${state.total - state.items.length} left)`))) : null].filter(Boolean));
    count.textContent = state.total ? tr(`${state.total} 個`, `${state.total}`) : '';
  };
  let timer = null;
  search.addEventListener('input', () => { clearTimeout(timer); timer = setTimeout(() => { state.q = search.value.trim(); load(); }, 250); });
  mine.addEventListener('change', () => { state.mine = mine.checked; load(); });
  archived.addEventListener('change', () => { state.archived = archived.checked; load(); });
  const want = placing;
  const m = want && want.moving;
  // Where it is now, itself or below it: not a place to move to. Another storage is another
  // dataset; a move is a rename on the NAS.
  const nowhere = !!m && (storage.id !== m.storage.id || (parent ? parent.id : null) === (m.parent_id ?? null)
    || (parent && (parent.id === m.id || parent.path.startsWith(`${m.path}/`))));
  // Below a volume that lets nobody else in, a project's volume could never be reached,
  // unless it is of the same project or one of its subgroups (DESIGN §10.2, §2.12). A user
  // group may be one of its members': the server says.
  const within = (x, top) => {
    for (let n = 0; x && n < 32; x = groups.find((y) => y.id === x.parent_id), n++) if (x.id === top) return true;
    return false;
  };
  const closed = !!(want && parent && parent.other_mode === 'none'
    && (want.draft || (want.group && want.group.kind !== 'user' && !within(want.group, parent.group_id))));
  const create = m ? (canCreate && !closed && !nowhere ? h('button', { class: 'primary', type: 'button', onclick: () => moveVolumeDialog(m, { storage, parent }) }, tr('移到這裡', 'Move here')) : null)
    : canCreate && !closed ? h('button', { class: 'primary', type: 'button', onclick: () => {
    const place = { storage, volume: parent };
    const done = (path) => { placing = null; go(path); };
    if (want && want.draft) return draftVolumeDialog(want.draft, place, templates, () => done(`/drafts/${want.draft.id}`));
    const group = want && want.group && groups.find((x) => x.id === want.group.id);
    createVolumeDialog({ t, places: [place], groups, templates, group, onCreated: want && want.group ? (made) => {
      toast(tr(`已建立 ${made[0].path}`, `Created ${made[0].path}`));
      done(`/groups/${want.group.id}`);
    } : null });
  } }, want && want.draft ? tr('規劃在這裡', 'Plan it here') : tr('在這裡建立', 'Create here')) : null;
  load();
  const why = () => {
    if (m && storage.id !== m.storage.id) return tr(`只能在 ${m.storage.name} 裡移動：在 NAS 上是改名，不複製`, `Only within ${m.storage.name}: on the NAS a move is a rename, nothing is copied`);
    if (m && nowhere && (parent ? parent.id : null) === (m.parent_id ?? null)) return tr(`${m.name} 現在就在這一層`, `${m.name} is at this level now`);
    if (m && nowhere) return tr(`不能移到 ${m.name} 自己底下`, `${m.name} cannot go below itself`);
    if (!canCreate) return m ? tr('這一層沒有開放你移進來；往下找有開放的分類', 'Moving in is not open to you at this level; look further down for a category that is')
      : tr('這一層沒有開放你建立；往下找有開放的分類', 'Creating is not open to you at this level; look further down for a category that is');
    if (!closed) return null;
    if (want.draft) return tr('這個存放區不讓其他人進入（其他人：無），專案成員會進不去，不能把專案的存放區規劃在這裡；請換個位置，或先把它的「其他人」改成唯讀',
      'This volume lets nobody else in (others: none), so the project\'s members could not reach a volume below it; plan it elsewhere, or let others read it first');
    return m ? tr(`這個存放區不讓其他人進入（其他人：無），「${groupLabel(want.group)}」的成員會進不去，不能移到這裡；請換個位置，或先把它的「其他人」改成唯讀`,
      `This volume lets nobody else in (others: none), so the members of "${groupLabel(want.group)}" could not reach a volume below it; move it elsewhere, or let others read it first`)
      : tr(`這個存放區不讓其他人進入（其他人：無），「${groupLabel(want.group)}」的成員會進不去，不能建在這裡；請換個位置，或先把它的「其他人」改成唯讀`,
        `This volume lets nobody else in (others: none), so the members of "${groupLabel(want.group)}" could not reach a volume below it; create it elsewhere, or let others read it first`);
  };
  return panel(parent ? tr('下層', 'Below') : tr('第一層', 'Top level'), { flush: true, actions: create, sub: why() },
    h('div', { class: 'toolbar' }, search,
      h('label', { class: 'check small' }, mine, h('span', null, tr('只看我的專案', 'My projects only'))),
      h('label', { class: 'check small' }, archived, h('span', null, tr('含已封存', 'With archived'))), count),
    list);
}

function placingBanner() {
  if (!placing) return null;
  const { group, draft, moving } = placing;
  const back = moving ? `/volumes/${moving.id}` : draft ? `/drafts/${draft.id}` : `/groups/${group.id}`;
  const text = moving
    ? tr(`正在為「${moving.name}」（${moving.storage.name}:/${moving.path}）找新位置：點進要移到的那一層，再按「移到這裡」。`, `Looking for a new place for "${moving.name}" (${moving.storage.name}:/${moving.path}): open the level it goes to, then press "Move here".`)
    : draft
    ? tr(`正在為草稿「${groupLabel(draft)}」找位置：點進要放的分類，再按「規劃在這裡」。`, `Looking for a place for the draft "${groupLabel(draft)}": open the category it belongs in, then press "Plan it here".`)
    : tr(`正在為「${groupLabel(group)}」找位置：點進要放的分類，再按「在這裡建立」。`, `Looking for a place for "${groupLabel(group)}": open the category it belongs in, then press "Create here".`);
  return h('p', { class: 'notice' }, text, ' ',
    h('button', { class: 'ghost small', type: 'button', onclick: () => { placing = null; go(back); } }, tr('取消', 'Cancel')));
}

/** Every storage of the teams I can see; with only one there is nothing to choose. */
async function pageBrowse() {
  const teams = await visibleTeams();
  const all = (await Promise.all(teams.map(async (t) => (await api('GET', `/teams/${t.id}/storages`).catch(() => [])).map((x) => [t, x])))).flat();
  if (all.length === 1) return pageBrowseStorage(all[0][1].id);
  const rows = all.map(([t, x]) => rowLink(`/browse/${x.id}`,
    h('td', null, link(`/browse/${x.id}`, x.name)), h('td', null, t.name), h('td', { class: 'small muted' }, ...whereCell(x, ''))));
  return h('div', { class: 'page' }, pageHead(tr('存放區', 'Volumes'), { sub: tr('選一個 storage 開始瀏覽。', 'Pick a storage to browse.') }), placingBanner(),
    panel(null, { flush: true }, table(['Storage', 'Team', tr('伺服器上的位置', 'On the servers')], rows, tr('還沒有 storage。', 'No storage yet.'))));
}

async function pageBrowseStorage(id) {
  const s = await api('GET', `/storages/${id}`);
  const t = await team(s.team_id);
  const [groups, templates] = await Promise.all([api('GET', `/teams/${t.id}/groups${teamAdmin(t) ? '' : '?mine=1'}`).catch(() => []), api('GET', '/volume-templates').catch(() => [])]);
  return h('div', { class: 'page' },
    pageHead(s.name, { crumbs: [link('/browse', tr('存放區', 'Volumes'))], sub: h('span', null, ...whereCell(s, '')),
      actions: teamAdmin(t) ? link(`/storages/${s.id}`, tr('storage 設定', 'Storage settings')) : null }),
    placingBanner(),
    levelPanel({ t, storage: s, parent: null, groups, templates, canCreate: canCreateIn(t, { storage: s, volume: null }) }));
}

/**
 * What a group uses on every mount point that measures it, and the limit it has there with
 * where that comes from (DESIGN §10.11).
 */
function groupUsagePanel(g, t, list) {
  const title = tr('用量與 Quota', 'Usage & quota');
  if (!list.length) return panel(title, null, h('p', { class: 'muted' }, tr('沒有掛載點在計算這個群組的用量。', 'No mount point measures this group\'s usage.')));
  const settings = teamAdmin(t) || isSys();
  const source = (r) => (r.own ? tr('這個掛載點個別設定', 'set for it on this mount point')
    : g.quota ? (g.kind === 'user' ? tr('群組的容量上限', 'the group\'s quota') : tr('專案的容量上限', 'the project\'s quota'))
      : tr('掛載點的預設', 'the mount point\'s default'));
  const rows = list.map(({ mount: m, row: r }) => h('tr', null,
    h('td', null, mono(`${m.nfs_host}:${m.nfs_path}`)),
    h('td', null, usageBar(r.used, r.limit)),
    h('td', null, limitText(r.limit), h('div', { class: 'muted small' }, source(r))),
    h('td', { class: 'small muted' }, m.quota_seen_at ? fmtTime(m.quota_seen_at) : '—'),
    settings ? h('td', { class: 'actions' }, link(`/quotas/${m.id}`, tr('設定', 'Settings'))) : null));
  return panel(title, { flush: true, sub: tr('NAS 約每 5 分鐘回報一次', 'Reported by the NAS about every 5 minutes') },
    table([tr('掛載點', 'Mount point'), tr('用量', 'Used'), tr('上限', 'Limit'), tr('回報時間', 'Reported'), settings ? '' : null].filter((x) => x != null), rows));
}

// ---- quotas (DESIGN §10.11) ---------------------------------------------------------------
// What each user and each project may use on the ZFS dataset behind a mount point, and
// what the NAS says they use. Sizes are typed and shown in GB of 1024³ bytes.

const QUOTA_MODE = { off: tr('關閉', 'off'), observe: tr('只讀用量', 'usage only'), enforce: tr('套用到 NAS', 'enforced on the NAS') };
const gb = (bytes) => (bytes == null ? '' : sizeInput(bytes));
const limitText = (bytes) => (bytes == null ? tr('不限', 'no limit') : sizeText(bytes));
/** "" → no limit; otherwise a size such as 200GB or 1TB. */
function parseGb(text) {
  const n = parseSize(text);
  if (n === 0) throw new Error(tr('請填大於 0 的大小，或留空表示不限', 'Give a size above 0, or leave it empty for no limit'));
  return n;
}
function usageBar(used, limit) {
  if (used == null) return h('span', { class: 'muted' }, tr('還沒有回報', 'not reported yet'));
  const pct = limit ? Math.min(100, Math.round((used / limit) * 100)) : 0;
  return h('div', { class: 'usage' },
    h('div', { class: 'usage-text' }, limit ? `${sizeText(used)} / ${sizeText(limit)}（${Math.round((used / limit) * 100)}%）` : sizeText(used)),
    limit ? h('div', { class: 'usage-track' }, h('div', { class: 'usage-fill' + (used >= limit ? ' over' : pct >= 90 ? ' near' : ''), vars: { '--pct': `${pct}%` } })) : null);
}

async function pageQuotas(mountId) {
  const v = await api('GET', `/mounts/${mountId}/usage`);
  const m = v.mount;
  const t = await team(m.team_id);
  const admin = teamAdmin(t);
  const where = `${m.nfs_host}:${m.nfs_path}`;
  const out = [pageHead(tr('用量與 quota', 'Usage & quotas'), { crumbs: [link(`/teams/${t.id}`, t.name), link(`/teams/${t.id}/usage`, tr('用量與 Quota', 'Usage & quotas'))],
    sub: h('span', null, mono(where), m.dataset ? [' · dataset ', mono(m.dataset)] : null),
    actions: m.dataset ? badge(QUOTA_MODE[m.quota_mode], m.quota_mode === 'enforce' ? 'ok' : m.quota_mode === 'observe' ? 'warn' : '') : null })];
  if (!m.dataset) {
    out.push(h('p', { class: 'notice' }, tr('這個掛載點還沒有填 ZFS dataset，所以沒有 quota。由 system admin 設定。', 'This mount point names no ZFS dataset yet, so there are no quotas here. A system admin sets it.')));
  } else if (m.quota_problem) {
    out.push(h('p', { class: 'notice warn' }, tr(`上一次和 NAS 同步失敗（${fmtTime(m.quota_seen_at)}）：${m.quota_problem}`, `The last sync with the NAS failed (${fmtTime(m.quota_seen_at)}): ${m.quota_problem}`)));
  } else if (!m.quota_seen_at && m.quota_mode !== 'off') {
    out.push(h('p', { class: 'notice' }, tr('還沒有機器回報用量：portal 那台的 agent 設定檔要有 [quota] 一節（ssh_user、ssh_key），並執行 account-agent-jobs。', 'No machine has reported usage yet: the agent on the portal\'s host needs a [quota] section in its config (ssh_user, ssh_key) and account-agent-jobs running.')));
  }
  if (admin || isSys()) {
    out.push(panel(tr('設定', 'Settings'), { sub: tr('quota 是設在整個 dataset 上的：一個人或一個專案在這個 dataset 裡所有的檔案都算，不分是不是在 storage 裡面', 'Quotas apply to the whole dataset: every file of a person or a project in it counts, inside a storage or not') }, makeForm({
      fields: [
        isSys() ? { name: 'dataset', label: tr('ZFS dataset（system admin）', 'ZFS dataset (system admin)'), value: m.dataset || '', placeholder: m.nfs_path.replace(/^\/mnt\//, ''), wide: true,
          hint: tr('NAS 上這個分享背後的 dataset 名稱，例如 MainPool/DS。留空就不管這裡的 quota', 'The name of the dataset behind this share on the NAS, e.g. MainPool/DS. Empty: no quotas here') } : null,
        { name: 'mode', label: tr('模式', 'Mode'), type: 'select', value: m.quota_mode, wide: true, options: [
          ['observe', tr('只讀用量：不改 NAS 上的 quota（先看清楚大家用多少）', 'Usage only: change nothing on the NAS (see what everybody uses first)')],
          ['enforce', tr('套用：把下面的上限設到 NAS，超過的人會立刻不能寫入', 'Enforce: set the limits below on the NAS; whoever is over cannot write from then on')],
          ['off', tr('關閉：不讀也不設', 'Off: neither read nor set')]] },
        { name: 'user_default', label: tr('每人預設上限', 'Default per user'), value: gb(m.quota_user_default), placeholder: tr('不限', 'no limit'), hint: tr('留空 = 不限。個別的人可以在下表另外設', 'Empty = no limit. A person can be given another below') },
        { name: 'group_default', label: tr('每個專案群組預設上限', 'Default per project group'), value: gb(m.quota_group_default), placeholder: tr('不限', 'no limit'),
          hint: tr('留空 = 不限。只用在自己沒有設上限（0）的專案群組；專案群組自己的上限優先', 'Empty = no limit. Only for project groups without a quota of their own (0); a project\'s own quota goes first') },
        // What this dataset's quotas cover: a dataset of homes counts users, one of managed
        // storage counts groups (DESIGN §10.11).
        { name: 'users', label: tr('計入每個人（user quota）', 'Count each person (user quota)'), type: 'checkbox', value: !!m.quota_users, wide: true,
          hint: tr('每個 uid 擁有的檔案；放 home 的 dataset 用這個', 'The files each uid owns; for a dataset of homes') },
        { name: 'projects', label: tr('計入專案群組（group quota）', 'Count project groups (group quota)'), type: 'checkbox', value: !!m.quota_projects, wide: true,
          hint: tr('每個專案群組 gid 的檔案，上限照專案群組自己的設定（預設 1 TB）；放 managed storage 的 dataset 用這個', 'The files of each project group\'s gid, limited by the project\'s own quota (1 TB by default); for a dataset of managed storage') },
        { name: 'user_groups', label: tr('計入每個人的 user group（group quota，預設 100 GB）', 'Count people\'s own groups (group quota, 100 GB by default)'), type: 'checkbox', value: !!m.quota_user_groups, wide: true,
          hint: tr('ZFS 的群組上限算的是整個 dataset 裡帶這個 gid 的所有檔案；user group 的 gid 就是使用者的主要群組，所以 home 與舊資料夾也會算進去。只在要這樣算的掛載點打開',
            'A ZFS group quota counts every file with that gid in the dataset; a user group\'s gid is the user\'s primary group, so home and old folders count too. Turn it on only where that is wanted') },
      ].filter(Boolean),
      onSubmit: async (f) => {
        const patch = {};
        if (isSys() && f.dataset !== (m.dataset || '')) patch.dataset = f.dataset || null;
        if (f.mode !== m.quota_mode) patch.mode = f.mode;
        const [u, g] = [parseGb(f.user_default), parseGb(f.group_default)];
        if (u !== m.quota_user_default) patch.user_default = u;
        if (g !== m.quota_group_default) patch.group_default = g;
        for (const k of ['users', 'projects', 'user_groups']) if (!!f[k] !== !!m[`quota_${k}`]) patch[k] = !!f[k];
        if (!Object.keys(patch).length) return toast(tr('沒有變更', 'No changes'));
        // Those already above a default they would get: counted by the portal, not here, as
        // there may be thousands.
        const above = async (kind, bytes, on) => (bytes == null || !on ? 0
          : (await api('GET', `/mounts/${m.id}/usage/rows?kind=${kind}&limit=1&above=${bytes}`)).total);
        const enforcing = patch.mode === 'enforce' || (m.quota_mode === 'enforce' && f.mode === 'enforce');
        const over = enforcing ? (await above('user', u, !!f.users)) + (await above('group', g, !!f.projects)) : 0;
        if (over && !window.confirm(tr(`有 ${over} 個目前用量已經超過預設上限，套用後他們會立刻不能寫入。確定要套用？`, `${over} already use more than the default limit and will not be able to write once this is enforced. Enforce anyway?`))) return undefined;
        await api('PATCH', `/mounts/${m.id}/quotas`, patch);
        await refresh();
        return toast(tr('已儲存；一分鐘內同步到 NAS', 'Saved; synced to the NAS within a minute'));
      },
    })));
  }
  const edit = (r, reload) => formDialog({
    title: tr(`${r.label} 的上限`, `Limit for ${r.label}`), columns: 1, submitText: tr('儲存', 'Save'),
    intro: tr(`目前：${r.own ? '個別設定' : '照預設'}，${limitText(r.limit)}。`, `Now: ${r.own ? 'a limit of its own' : 'the default'}, ${limitText(r.limit)}.`),
    fields: [
      { name: 'how', label: tr('上限', 'Limit'), type: 'select', value: r.own ? (r.limit == null ? 'none' : 'own') : 'default', wide: true,
        options: [['default', tr('照這個掛載點的預設', 'The mount point\'s default')], ['own', tr('個別設定（填下面的數字）', 'Its own (the number below)')], ['none', tr('不限', 'No limit')]] },
      { name: 'gb', label: tr('大小（例：200GB、1TB）', 'Size (e.g. 200GB, 1TB)'), value: r.own && r.limit != null ? gb(r.limit) : '', wide: true },
    ],
    onSubmit: async (f) => {
      const body = { kind: r.kind, id: r.id };
      if (f.how === 'none') body.limit = null;
      if (f.how === 'own') {
        body.limit = parseGb(f.gb);
        if (body.limit == null) throw new Error(tr('請填大小', 'Give a size'));
      }
      await api('PUT', `/mounts/${m.id}/quotas`, body);
      toast(tr('已儲存', 'Saved'));
      await reload();
    },
  });
  if (m.dataset && m.quota_mode !== 'off') {
    // Only what this mount point's quotas cover, a page at a time.
    const onEdit = admin ? edit : null;
    if (m.quota_users) out.push(panel(tr('每個人', 'Per user'), { flush: true }, usageList({ m, kind: 'user', size: v.users.count, detail: true, onEdit })));
    if (m.quota_projects || m.quota_user_groups) {
      out.push(panel(tr('每個群組', 'Per group'), { flush: true }, usageList({ m, kind: 'group', size: v.groups.count, others: v.groups.others, detail: true, onEdit })));
    }
    if (m.quota_seen_at) out.push(h('p', { class: 'muted small' }, tr(`用量是 NAS 在 ${fmtTime(m.quota_seen_at)} 回報的，約每 5 分鐘更新。`, `Usage is what the NAS reported at ${fmtTime(m.quota_seen_at)}; it is refreshed about every 5 minutes.`)));
  }
  return h('div', { class: 'page' }, ...out);
}

// ---- file browser (DESIGN §10.10) --------------------------------------------------------
// What is really on the NAS, a directory at a time, as the person could list it on a node.
// Inside a storage the directories that are volumes say so; outside it everything is only
// looked at, and a folder of one's own can be moved into a volume.

const fileLink = (mountId, path) => `/files/${mountId}${String(path).split('/').filter(Boolean).map((x) => '/' + encodeURIComponent(x)).join('')}`;
function modeText(kind, mode) {
  const bit = (n, c) => (mode & n ? c : '-');
  const exec = (x, special, lower, upper) => (mode & special ? (mode & x ? lower : upper) : bit(x, 'x'));
  return ({ dir: 'd', link: 'l', file: '-' }[kind] || '?') + bit(0o400, 'r') + bit(0o200, 'w') + exec(0o100, 0o4000, 's', 'S')
    + bit(0o040, 'r') + bit(0o020, 'w') + exec(0o010, 0o2000, 's', 'S') + bit(0o004, 'r') + bit(0o002, 'w') + exec(0o001, 0o1000, 't', 'T');
}
function sizeText(n) {
  const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
  let i = 0;
  let x = n;
  while (x >= 1024 && i < units.length - 1) { x /= 1024; i += 1; }
  return `${i && x < 10 ? x.toFixed(1) : Math.round(x)} ${units[i]}`;
}
const LIST_CODE = {
  denied: tr('你沒有權限看這個資料夾，和在節點上 ls 的結果一樣。', 'You may not look into this folder, just as ls on a node would say.'),
  not_found: tr('NAS 上沒有這個資料夾。', 'There is no such folder on the NAS.'),
  not_a_directory: tr('這不是資料夾。', 'This is not a folder.'),
  not_mounted: tr('執行工作的機器沒有掛載這個位置。', 'The machine doing the jobs has not mounted this place.'),
  offline: tr('沒有機器在回應：portal 那台的 account-agent-jobs 服務沒有在執行，或連不到 portal。', 'No machine is answering: account-agent-jobs is not running on the portal\'s host, or cannot reach the portal.'),
  timeout: tr('執行工作的機器沒有及時回應，請再試一次。', 'The machine doing the jobs did not answer in time; try again.'),
};

async function pageFilesHome() {
  const teams = await visibleTeams();
  const all = (await Promise.all(teams.map(async (t) => (await api('GET', `/teams/${t.id}/mounts`).catch(() => [])).map((m) => [t, m])))).flat();
  if (all.length === 1) return pageFiles(String(all[0][1].id), '');
  const rows = all.map(([t, m]) => rowLink(fileLink(m.id, ''), h('td', null, link(fileLink(m.id, ''), mono(`${m.nfs_host}:${m.nfs_path}`))), h('td', null, t.name)));
  return h('div', { class: 'page' }, pageHead(tr('檔案', 'Files'), { sub: tr('NAS 上實際的資料夾與檔案。選一個掛載點開始。', 'The folders and files actually on the NAS. Pick a mount point to start.') }),
    panel(null, { flush: true }, table([tr('掛載點', 'Mount point'), 'Team'], rows, tr('還沒有掛載點；system admin 在 team 的 Storage 分頁新增。', 'No mount points yet; a system admin adds them on a team\'s Storage tab.'))));
}

/** Moves a folder outside the storages into a volume: one I manage, or one made right now. */
async function importFolderDialog({ t, listing, entry }) {
  const source = `${listing.nfs_path}/${entry.name}`;
  const covered = new Set(listing.covered.map((x) => x.id));
  const NEW = 'new';
  const mine = (await api('GET', '/me/volumes').catch(() => []))
    .filter((v) => covered.has(v.storage.id) && !v.archived_at && managesGroup(t, v.group_id));
  const queue = async (volumeId, f) => {
    await api('POST', `/volumes/${volumeId}/jobs`, { kind: 'import', source, mode: f.mode, then_repair: f.then_repair });
    toast(f.then_repair ? tr('已排入：搬完後接著修正權限', 'Queued: permissions are repaired once it is moved') : tr('已排入；搬完後記得按「修正權限」', 'Queued; press "Repair permissions" once it is done'));
    openTab.set(`volume:${volumeId}`, 'data');
    go(`/volumes/${volumeId}`);
  };
  formDialog({
    title: tr(`把 ${entry.name} 搬進存放區`, `Move ${entry.name} into a volume`), columns: 1, submitText: tr('下一步', 'Next'),
    intro: tr(`來源：${source}。在 NAS 上直接改名搬入，不複製，所以不管多大都是瞬間完成。存放區裡已經有同名的東西時，那一項留在原地。`,
      `From: ${source}. It is renamed into place on the NAS; nothing is copied, so it takes no time whatever the size. Where the volume already has something of the same name, that entry stays where it was.`),
    fields: [
      { name: 'dest', label: tr('搬到哪個存放區', 'Into which volume'), type: 'select', wide: true, value: mine.length ? mine[0].id : NEW,
        options: [...mine.map((v) => [v.id, `${v.storage.name}: ${v.path}`]), [NEW, tr('＋ 新建一個存放區…', '+ A new volume…')]],
        hint: tr('列出的是你管理的存放區；選「新建」會接著問要建在哪個分類、歸哪個專案群組', 'Listed are the volumes you manage; "a new volume" goes on to ask in which category and for which project group') },
      { name: 'mode', label: tr('搬什麼', 'What to move'), type: 'select', wide: true, value: 'contents', options: [
        ['contents', tr(`${entry.name} 裡面的東西（原資料夾留下空殼）`, `What is in ${entry.name} (the emptied folder stays)`)],
        ['folder', tr(`整個 ${entry.name}，成為存放區裡的一個子資料夾`, `${entry.name} itself, as a sub-folder of the volume`)]] },
      { name: 'then_repair', label: tr('搬完接著修正權限', 'Repair permissions right after'), type: 'checkbox', value: true,
        hint: tr('把搬進來的檔案改成存放區的群組與權限，擁有者不動。不勾的話它們會留著舊的群組和權限', 'Gives what was moved the volume\'s group and access; owners stay. Unticked, it keeps its old group and modes') },
    ],
    onSubmit: async (f) => {
      if (f.dest !== NEW) return queue(Number(f.dest), f);
      const [groups, templates, ...pages] = await Promise.all([
        api('GET', `/teams/${t.id}/groups${teamAdmin(t) ? '' : '?mine=1'}`), api('GET', '/volume-templates').catch(() => []),
        ...listing.covered.map((x) => api('GET', `/storages/${x.id}/volumes?open=1&limit=200`).then(async (p) => ({ storage: await api('GET', `/storages/${x.id}`), items: p.items })))]);
      const places = pages.flatMap((p) => p.items.map((volume) => ({ storage: p.storage, volume }))).filter((place) => canCreateIn(t, place));
      if (!places.length) throw new Error(tr('沒有你可以建立存放區的分類；請管理員在分類上開放「可建立下層」。', 'There is no category you may create a volume in; ask an admin to allow creating below one.'));
      // The first dialog closes after this returns; the next one opens on top of the page.
      setTimeout(() => createVolumeDialog({ t, places, groups, templates, name: entry.name, onCreated: (made) => queue(made[0].id, f) }), 0);
    },
  });
}

async function pageFiles(mountId, rest) {
  const segments = (rest || '').split('/').filter(Boolean).map(decodeURIComponent);
  const path = segments.join('/');
  let r;
  try {
    r = await api('GET', `/mounts/${mountId}/files?path=${encodeURIComponent(path)}`);
  } catch (e) {
    // The page still says where it is, so that one can go back up.
    const code = e.status === 503 && /in time/.test(e.message) ? 'timeout' : e.status === 503 ? 'offline' : null;
    return h('div', { class: 'page' }, pageHead(segments[segments.length - 1] || tr('檔案', 'Files'), { crumbs: [link('/files', tr('檔案', 'Files')), segments.length ? link(fileLink(mountId, segments.slice(0, -1).join('/')), tr('上一層', 'Up')) : null].filter(Boolean) }),
      h('p', { class: 'notice warn' }, code ? LIST_CODE[code] : describe(e)));
  }
  const t = await team(r.mount.team_id);
  const people = await teamPeople(t.id);
  const crumbs = [link('/files', tr('檔案', 'Files')), link(fileLink(mountId, ''), `${r.mount.nfs_host}:${r.mount.nfs_path}`),
    ...segments.slice(0, -1).map((x, i) => link(fileLink(mountId, segments.slice(0, i + 1).join('/')), x))];
  const managed = r.zone === 'managed';
  const mayImport = (e) => !managed && e.kind === 'dir' && !e.storage && r.covered.length > 0 && (r.me.admin || e.uid === r.me.uid);
  const kindCell = (e) => {
    if (e.volume) return [badge(e.volume.archived ? tr('存放區（已封存）', 'volume (archived)') : tr('存放區', 'volume'), e.volume.archived ? 'danger' : 'accent'), e.volume.group_label ? h('span', { class: 'muted small' }, ` ${e.volume.group_label}`) : null];
    if (e.storage) return badge(tr(`Managed Storage：${e.storage.name}`, `Managed storage: ${e.storage.name}`), 'ok');
    return h('span', { class: 'muted' }, { dir: tr('資料夾', 'folder'), file: tr('檔案', 'file'), link: tr('連結', 'link') }[e.kind] || tr('其他', 'other'));
  };
  const rows = r.entries.map((e) => {
    const into = fileLink(mountId, path ? `${path}/${e.name}` : e.name);
    const name = e.kind === 'dir' ? link(into, mono(e.name + '/')) : mono(e.name);
    const cells = [
      h('td', null, name),
      h('td', null, kindCell(e)),
      h('td', null, e.owner ? personLabel(e.owner, people.get(e.owner)) : h('span', { class: 'muted' }, e.uid === 0 ? 'root' : e.uid)),
      h('td', null, e.group || h('span', { class: 'muted' }, e.gid === 0 ? 'root' : e.gid)),
      h('td', null, mono(modeText(e.kind, e.mode))),
      h('td', { class: 'num' }, e.kind === 'file' ? sizeText(e.size) : ''),
      h('td', { class: 'muted small' }, fmtTime(e.mtime)),
      h('td', { class: 'actions' },
        e.volume ? h('a', { class: 'button small', href: `#/volumes/${e.volume.id}`, onclick: (ev) => ev.stopPropagation() }, tr('存放區頁', 'Volume page')) : null,
        mayImport(e) ? h('button', { class: 'small', type: 'button', onclick: (ev) => { ev.stopPropagation(); importFolderDialog({ t, listing: r, entry: e }).catch((err) => toast(describe(err), 'error')); } }, tr('匯入…', 'Import…')) : null)];
    return e.kind === 'dir' ? rowLink(into, ...cells) : h('tr', null, ...cells);
  });
  const where = `${r.mount.nfs_host}:${r.nfs_path}`;
  return h('div', { class: 'page' },
    pageHead(segments[segments.length - 1] || `${r.mount.nfs_path}`, { crumbs, sub: h('span', null, mono(where), ' ', copyButton(where)),
      actions: [managed ? badge(tr(`Managed Storage：${r.storage.name}`, `Managed storage: ${r.storage.name}`), 'ok') : badge(tr('未納管 · 只能看', 'unmanaged · view only')),
        r.volume ? h('a', { class: 'button', href: `#/volumes/${r.volume.id}` }, tr('存放區頁', 'Volume page')) : null] }),
    h('p', { class: 'notice' }, managed
      ? tr('這裡由 portal 管理。標成「存放區」的資料夾有自己的群組與權限，點「存放區頁」設定；其他是一般的資料夾和檔案，請在節點上操作。看得到什麼和你在節點上的權限一樣。',
        'The portal manages this place. Folders marked "volume" have a group and access of their own, set on their volume page; the rest are plain folders and files, handled on the nodes. What you see is what your permissions on the nodes let you see.')
      : tr('這裡不歸 portal 管，只能看。擁有者是你自己的資料夾可以「匯入」到存放區：在 NAS 上直接搬過去，不複製。看得到什麼和你在節點上的權限一樣。',
        'The portal does not manage this place; it can only be looked at. A folder you own can be imported into a volume: it is moved there on the NAS, without copying. What you see is what your permissions on the nodes let you see.')),
    r.code ? h('p', { class: 'notice warn' }, LIST_CODE[r.code] || r.message) : null,
    r.code ? null : panel(null, { flush: true },
      table([tr('名稱', 'Name'), tr('類型', 'Kind'), tr('擁有者', 'Owner'), tr('群組', 'Group'), tr('權限', 'Mode'), tr('大小', 'Size'), tr('修改時間', 'Modified'), ''], rows, tr('這個資料夾是空的。', 'This folder is empty.')),
      r.truncated ? h('div', { class: 'panel-foot muted' }, tr(`只列出前 ${r.entries.length} 個，這個資料夾共有 ${r.total} 個。`, `Only the first ${r.entries.length} are listed; this folder has ${r.total}.`)) : null));
}

// A place to create a volume in: a storage itself, or below one of its volumes. Two things
// are needed (DESIGN §10.2): the place lets you, and you speak for the group it will be of.
function canCreateIn(t, { storage, volume }) {
  if (volume && (volume.archived_at || !volume.group_id)) return false;
  if (teamAdmin(t)) return true;
  if (volume && (me.owner_of.includes(volume.group_id) || me.admin_of.includes(volume.group_id))) return true;
  const policy = (volume || storage).child_policy;
  if (policy === 'members') return !!volume && me.member_of.includes(volume.group_id);
  return policy === 'everyone' && !!myUserIn(t.id);
}
const managesGroup = (t, gid) => teamAdmin(t) || me.owner_of.includes(gid) || me.admin_of.includes(gid);
/** Who asks for a group's plans: its managers, and members given the entitlement (DESIGN §11.2). */
const plansFor = (t, gid) => managesGroup(t, gid) || (me.plans_of || []).includes(gid);
const placeLabel = ({ storage, volume }) => `${storage.name}:/${volume ? volume.path + '/' : ''}`;
const templateDirs = (subs, prefix = '') => (subs || []).flatMap((x) => [prefix + x.name, ...templateDirs(x.subs, `${prefix}${x.name}/`)]);

/**
 * Creating a volume: where, whose, its name, with which template. `group` preselects whose
 * it is. The name follows the group and the template follows the place until they are typed.
 */
function createVolumeDialog({ t, places, groups, templates, group, name, onCreated }) {
  const NEW = 'new';
  const mine = myUserIn(t.id);
  const own = mine ? groups.find((x) => x.kind === 'user' && x.owner_user_id === mine.id) : null;
  const projects = groups.filter((x) => x.kind !== 'user' && x.status === 'active' && managesGroup(t, x.id));
  // Where new projects are reviewed, one cannot be made and used in the same breath.
  const reviewed = t.group_approval && !teamAdmin(t);
  const groupOptions = [
    ...(own ? [[own.id, tr(`我自己（${own.name}）`, `Myself (${own.name})`)]] : []),
    ...projects.map((x) => [x.id, groupLabel(x)]),
    ...(reviewed ? [] : [[NEW, tr('＋ 建立新的專案群組…', '+ New project group…')]]),
  ];
  if (!groupOptions.length) {
    toast(tr('你還沒有專案群組：先到總覽「建立專案」，在草稿裡規劃存放區。', 'You have no project group yet: use "Create project" on the overview and plan its volumes in the draft.'), 'error');
    return;
  }
  const defaultGroup = (place) => {
    if (group) return group.id;
    if (place.volume && place.volume.child_owner === 'creator' && own) return own.id;
    return projects.length ? projects[0].id : reviewed ? groupOptions[0][0] : NEW;
  };
  const defaultTemplate = (place) => {
    const at = place.volume || place.storage;
    return at.child_policy !== 'managers' && templates.some((x) => x.key === at.child_template) ? at.child_template : '';
  };
  const preview = h('div', { class: 'secret' }, '—');
  const fields = [
    places.length > 1 ? { name: 'place', label: tr('位置', 'Where'), type: 'select', wide: true, value: 0, options: places.map((x, i) => [i, placeLabel(x)]) } : null,
    { name: 'group', label: tr('專案群組', 'Project group'), type: 'select', wide: true, value: defaultGroup(places[0]), options: groupOptions },
    { name: 'g_display', label: tr('新專案群組的名稱', 'Name of the new project group'), wide: true },
    { name: 'g_id', label: tr('新專案群組的 id', 'Id of the new project group'), wide: true, hint: ID_HINT },
    { name: 'g_vis', label: tr('可見度', 'Visibility'), type: 'select', value: 'private', options: VIS_OPTIONS, wide: true },
    { name: 'name', label: tr('存放區名稱', 'Volume name'), required: true, wide: true },
    { name: 'template', label: tr('模板', 'Template'), type: 'select', wide: true, value: defaultTemplate(places[0]),
      options: [['', tr('不用模板', 'No template')], ...templates.map((x) => [x.key, x.name])] },
  ].filter(Boolean);
  const dlg = formDialog({
    title: tr('建立存放區', 'Create volume'), fields, submitText: tr('建立', 'Create'), columns: 1,
    intro: places.length > 1 ? null : tr(`建在 ${placeLabel(places[0])} 底下。`, `Created in ${placeLabel(places[0])}.`),
    onSubmit: async (f) => {
      const place = places[Number(f.place || 0)];
      if (!f.name) throw new Error(tr('請填存放區名稱', 'Fill in a volume name'));
      const body = { name: f.name, template: f.template || null };
      if (f.group === NEW) {
        if (!f.g_display) throw new Error(tr('請填新專案群組的名稱', 'Fill in the name of the new project group'));
        checkGroupId(f.g_id);
        body.new_group = { name: f.g_id, display_name: f.g_display, visibility: f.g_vis };
      } else body.group = Number(f.group);
      const made = await api('POST', place.volume ? `/volumes/${place.volume.id}/children` : `/storages/${place.storage.id}/volumes`, body);
      if (f.group === NEW) await loadMe();
      if (onCreated) return onCreated(made);
      toast(tr(`已建立 ${made[0].path}${made.length > 1 ? `（連同底下 ${made.length - 1} 個）` : ''}`,
        `Created ${made[0].path}${made.length > 1 ? ` (and ${made.length - 1} below it)` : ''}`));
      await refresh();
    },
  });
  const form = dlg.querySelector('form');
  const el = form.elements;
  const touched = new Set();
  const hiddenId = privateId();
  for (const k of ['group', 'name', 'template', 'g_id']) el[k].addEventListener('input', () => touched.add(k));
  const place = () => places[Number(el.place ? el.place.value : 0)];
  const sync = (changed) => {
    if (changed === 'place') {
      if (!touched.has('group')) el.group.value = String(defaultGroup(place()));
      if (!touched.has('template')) el.template.value = defaultTemplate(place());
    }
    const fresh = el.group.value === NEW;
    for (const k of ['g_display', 'g_id', 'g_vis']) el[k].closest('label').style.display = fresh ? '' : 'none';
    if (fresh && !touched.has('g_id')) el.g_id.value = el.g_vis.value === 'private' ? hiddenId : slugify(el.g_display.value);
    if (!touched.has('name')) {
      const g = groups.find((x) => String(x.id) === el.group.value);
      el.name.value = fresh ? defaultVolumeName({ name: el.g_display.value }) : g ? defaultVolumeName(g) : '';
    }
    const tpl = templates.find((x) => x.key === el.template.value);
    const at = place();
    const name = el.name.value.trim() || tr('（請填名稱）', '(fill in a name)');
    const dirs = tpl ? templateDirs(tpl.subs) : [];
    preview.textContent = nfsTarget(at.storage, `${at.volume ? at.volume.path + '/' : ''}${name}`)
      + (dirs.length ? tr(`\n連同：${dirs.join('、')}`, `\nWith: ${dirs.join(', ')}`) : '');
  };
  form.querySelector('.form-error').before(h('label', { class: 'field' }, h('span', null, tr('NAS 上的位置', 'Location on the NAS')), preview));
  form.addEventListener('input', (ev) => sync(ev.target.name));
  if (name) { el.name.value = name; touched.add('name'); }
  sync('place');
  el.name.focus();
  el.name.select();
}

function volumesPanel({ g, volumes, storages, add }) {
  const holder = h('div');
  const archivedCount = volumes.filter((v) => v.archived_at).length;
  const toggle = h('input', { type: 'checkbox' });
  const draw = () => holder.replaceChildren(volumeTree(volumes, { showArchived: toggle.checked, storages }));
  toggle.addEventListener('change', draw);
  draw();
  return panel(tr('存放區', 'Volumes'), {
    flush: true,
    sub: tr(`${volumes.length - archivedCount} 個使用中${archivedCount ? `、${archivedCount} 個已封存` : ''}`,
      `${volumes.length - archivedCount} in use${archivedCount ? `, ${archivedCount} archived` : ''}`),
    actions: [archivedCount ? h('label', { class: 'check small' }, toggle, h('span', null, tr('顯示已封存', 'Show archived'))) : null, ...(add || [])],
  }, holder);
}

// ---- project drafts (DESIGN §2.9) ----------------------------------------------------------
// A project as it is being drafted: the project group's settings, who is in it and the volumes
// it is to get. Nothing of it exists until it is created (or approved); then everything is
// checked again, and what is in the way is listed here.

const PROBLEM = {
  name_invalid: tr('id 的格式不對', 'the id is not a valid group name'),
  name_taken: tr('這個 id 已經有群組在用', 'a group already has this id'),
  owner_limit: tr('申請人擁有或加入的群組已經到上限', 'whoever asked owns or is in as many groups as allowed'),
  drafter_gone: tr('建立草稿的帳號已經不在了', 'the account that drafted it is gone'),
  storage_gone: tr('storage 已經不在了', 'the storage is gone'),
  parent_gone: tr('上層的存放區已經不在了', 'the volume above is gone'),
  parent_archived: tr('上層的存放區已經封存', 'the volume above is archived'),
  not_allowed: tr('這個位置不能再建立存放區', 'volumes may no longer be created there'),
  closed_above: tr('上層存放區不讓其他人進入（其他人：無），專案成員會進不去；請換個位置，或請上層的管理者把「其他人」改成唯讀',
    'the volume above lets nobody else in (others: none), so the project could not reach it; plan it elsewhere, or ask whoever manages the volume above to let others read it'),
  volume_name_invalid: tr('名稱不能用', 'the name cannot be used'),
  volume_taken: tr('這個位置已經有同名的存放區', 'a volume of that name is there already'),
  volume_twice: tr('同一個位置規劃了兩次', 'planned twice'),
};

/** A volume for a draft, at the place picked level by level; made when the project is. */
function draftVolumeDialog(d, place, templates, onAdded) {
  const at = place.volume || place.storage;
  const preview = h('div', { class: 'secret' }, '—');
  const dlg = formDialog({
    title: tr('規劃存放區', 'Plan a volume'), columns: 1, submitText: tr('加入草稿', 'Add to the draft'),
    intro: tr(`草稿「${groupLabel(d)}」的存放區，規劃在 ${placeLabel(place)} 底下；專案建立時一起建立。`,
      `A volume of the draft "${groupLabel(d)}", planned in ${placeLabel(place)}; it is made together with the project.`),
    fields: [
      { name: 'name', label: tr('名稱', 'Name'), required: true, wide: true, value: defaultVolumeName(d) },
      { name: 'template', label: tr('模板', 'Template'), type: 'select', wide: true,
        value: at.child_policy !== 'managers' && templates.some((x) => x.key === at.child_template) ? at.child_template : '',
        options: [['', tr('不用模板', 'No template')], ...templates.map((x) => [x.key, x.name])] },
    ],
    onSubmit: async (f) => {
      const body = { name: f.name, template: f.template };
      if (place.volume) body.parent = place.volume.id; else body.storage = place.storage.id;
      await api('POST', `/drafts/${d.id}/volumes`, body);
      toast(tr(`已規劃 ${placeLabel(place)}${f.name}`, `Planned ${placeLabel(place)}${f.name}`));
      onAdded();
    },
  });
  const form = dlg.querySelector('form');
  const el = form.elements;
  const sync = () => {
    const tpl = templates.find((x) => x.key === el.template.value);
    const dirs = tpl ? templateDirs(tpl.subs) : [];
    preview.textContent = nfsTarget(place.storage, `${place.volume ? place.volume.path + '/' : ''}${el.name.value.trim() || '…'}`)
      + (dirs.length ? tr(`\n連同：${dirs.join('、')}`, `\nWith: ${dirs.join(', ')}`) : '');
  };
  form.querySelector('.form-error').before(h('label', { class: 'field' }, h('span', null, tr('NAS 上的位置', 'Location on the NAS')), preview));
  form.addEventListener('input', sync);
  sync();
  el.name.focus();
  el.name.select();
}

// ---- volume ----------------------------------------------------------------------------

// Creating volumes below one is a permission of its own, beside read / write (DESIGN §10.2):
// one box for the project group's members, one for everyone else in the team. Managers
// always may. Writable without the box means plain mkdir: a directory of this volume's group.
const membersMayCreate = (v) => v.child_policy === 'members' || v.child_policy === 'everyone';
const othersMayCreate = (v) => v.child_policy === 'everyone';
const SUB_TAG = tr('可建立下層', 'may create below');
const accessText = (mode, may) => (may ? `${MODE[mode]} · ${SUB_TAG}` : MODE[mode]);
/** "group rw / others ro", with the permission to create below where there is one. */
const accessLine = (v) => tr(
  `group ${accessText(v.group_mode, membersMayCreate(v))} ／ 其他 ${accessText(v.other_mode, othersMayCreate(v))}`,
  `group ${accessText(v.group_mode, membersMayCreate(v))} / others ${accessText(v.other_mode, othersMayCreate(v))}`);
const CHILD_HINT = tr('打勾：可以在 portal 建立下一層存放區，歸自己能代表的群組（自己、自己管理的專案群組，或當場新建）。沒打勾但可寫：只能直接 mkdir，建出來的目錄屬於這個存放區的群組。owner、admins 與 team admin 一律可以建',
  'Ticked: may create a volume below this one in the portal, for a group they speak for (themselves, a project group they manage, or a new one). Writable but not ticked: plain mkdir only, and the directory belongs to this volume\'s group. The owner, the admins and team admins always may');
const CHILD_OWNER = { project: tr('專案群組（建立時選或新建）', 'A project group (picked or made when creating)'), creator: tr('建立者自己', 'The creator themselves') };
const templateOptions = (templates, current) => [['', tr('不用模板', 'No template')], ...templates.map((x) => [x.key, x.name]),
  ...(current && !templates.some((x) => x.key === current) ? [[current, tr(`${current}（已刪除）`, `${current} (deleted)`)]] : [])];

/** The two boxes follow the modes: others need a way in, and what others may, members may too. */
function wireChildBoxes(form) {
  const { other_mode: other, members_create: mem, others_create: oth } = form.elements;
  const sync = () => {
    if (other.value === 'none') oth.checked = false;
    oth.disabled = other.value === 'none';
    if (oth.checked) mem.checked = true;
    mem.disabled = oth.checked;
  };
  other.addEventListener('change', sync);
  oth.addEventListener('change', sync);
  sync();
}
const childPolicyOf = (f) => (f.others_create ? 'everyone' : f.members_create ? 'members' : 'managers');

// Work on the NAS for one volume (DESIGN §10.8): moving an old directory in, and repairing
// group and modes of what is in it. A machine running `portal-agent jobs` does it; the panel
// shows how far it is and looks again every two seconds while a job is open.
const JOB_KIND = { repair: tr('修正權限', 'Repair permissions'), import: tr('匯入舊資料夾', 'Import old folder'),
  rename: tr('改名或移動', 'Rename or move'), remove: tr('刪除', 'Remove'), archive: tr('搬進垃圾桶', 'Move to the trash'), restore: tr('從垃圾桶還原', 'Restore from the trash'),
  measure: tr('計算大小', 'Measure'), purge: tr('永久刪除', 'Delete for good') };

/**
 * Waits for a job the machine at the NAS does for a volume (a rename, a move into the trash)
 * and says how it went (DESIGN §10.4). `gone` runs when the volume no longer exists: it was
 * removed or purged.
 */
async function followJob(v, job, { done, gone }) {
  toast(tr('已送出，等 NAS 那台機器執行…', 'Sent; waiting for the machine at the NAS…'));
  for (let i = 0; i < 90; i++) {
    await new Promise((r) => setTimeout(r, 1000));
    let jobs;
    try {
      jobs = (await api('GET', `/volumes/${v.id}/jobs`)).jobs;
    } catch (e) {
      if (e.status === 404 && gone) return gone();
      throw e;
    }
    const j = jobs.find((x) => x.id === job.id);
    if (!j) return gone ? gone() : refresh();
    if (j.status === 'done') return done();
    if (j.status === 'failed' || j.status === 'cancelled') {
      toast(`${JOB_KIND[j.kind]}：${j.message || JOB_STATUS[j.status][0]}`, 'error');
      return refresh();
    }
  }
  toast(tr('機器還沒做完；稍後到「NAS 上的資料」看進度', 'The machine has not finished yet; see "Data on the NAS" later'), 'error');
  return refresh();
}
const JOB_STATUS = {
  queued: [tr('等待中', 'waiting'), 'warn'], running: [tr('進行中', 'running'), 'accent'], done: [tr('完成', 'done'), 'ok'],
  failed: [tr('有問題', 'problems'), 'danger'], cancelled: [tr('已取消', 'cancelled'), ''],
};

function jobsPanel(v, { manager, admin }) {
  // A team admin moves any old folder in; the volume's managers their own, from where the
  // storage says the old data is.
  const root = v.storage.mount_path;
  const mayImport = admin || (manager && !!root);
  const body = h('div', { class: 'stack tight' });
  const box = panel(tr('NAS 上的資料', 'Data on the NAS'), { sub: tr('由掛著 NAS 的那台機器（portal-agent jobs）執行', 'Carried out by the machine that mounts the NAS (portal-agent jobs)') }, body);
  let wasOpen = false;
  let timer = null;
  const ask = async (payload, done) => {
    try {
      await api('POST', `/volumes/${v.id}/jobs`, payload);
      toast(done);
      await look();
    } catch (e) { toast(describe(e), 'error'); }
  };
  const importDialog = () => formDialog({
    title: tr(`把舊資料夾搬進 ${v.path}`, `Move an old folder into ${v.path}`), columns: 1, submitText: tr('搬進來', 'Move in'),
    intro: tr('在 NAS 上直接改名搬入，不複製資料，所以不管多大都是瞬間完成；條件是舊資料夾和這個 storage 在同一個 dataset，而且執行的機器用同一個掛載看得到兩邊。存放區裡已經有同名的東西時，那一項留在原地。搬進來的檔案還帶著舊的群組和權限：搬完再按「修正權限」。',
      'It is renamed into place on the NAS; nothing is copied, so it takes no time whatever the size. That needs the old folder and this storage to be in one dataset, and the machine doing it to see both through one mount. Where the volume already has something of the same name, that entry stays where it was. What is moved in keeps its old group and modes: press "Repair permissions" afterwards.'),
    fields: [
      { name: 'source', label: tr('舊資料夾在 NAS 上的路徑', 'Path of the old folder on the NAS'), required: true, wide: true,
        value: admin || !root ? '' : `${root}/`, placeholder: `${root || v.storage.nfs_path.replace(/\/[^/]+\/?$/, '')}/old-data/${v.name}`,
        hint: admin
          ? tr(`絕對路徑，不能在 storage（${v.storage.nfs_path}）裡面`, `An absolute path, not inside the storage (${v.storage.nfs_path})`)
          : tr(`必須在同一個掛載點（${root}）底下、不在 storage（${v.storage.nfs_path}）裡面，而且這個資料夾的擁有者是你自己`,
            `It has to be in the same mount point (${root}), not inside the storage (${v.storage.nfs_path}), and the folder has to be owned by you`) },
      { name: 'mode', label: tr('搬什麼', 'What to move'), type: 'select', wide: true, value: 'contents', options: [
        ['contents', tr('資料夾裡面的東西（舊資料夾留下空殼）', 'What is in the folder (the emptied folder stays)')],
        ['folder', tr('整個資料夾，成為這裡的一個子資料夾', 'The folder itself, as a sub-folder here')]] },
    ],
    onSubmit: async (f) => {
      if (!f.source.startsWith('/')) throw new Error(tr('請填 NAS 上的絕對路徑，以 / 開頭', 'Give an absolute path on the NAS, starting with /'));
      await api('POST', `/volumes/${v.id}/jobs`, { kind: 'import', source: f.source, mode: f.mode });
      toast(tr('已排入；搬完後記得按「修正權限」', 'Queued; press "Repair permissions" once it is done'));
      await look();
    },
  });
  const counts = (j) => (['rename', 'remove', 'archive', 'restore'].includes(j.kind) ? ''
    : j.kind === 'import'
    ? tr(`搬了 ${j.changed} 項（共 ${j.scanned} 項）`, `${j.changed} of ${j.scanned} entries moved`)
    : j.kind === 'measure' ? tr(`看過 ${j.scanned.toLocaleString()} 個`, `${j.scanned.toLocaleString()} looked at`)
    : j.kind === 'purge' ? tr(`刪了 ${j.changed.toLocaleString()} 個`, `${j.changed.toLocaleString()} deleted`)
    : tr(`看過 ${j.scanned.toLocaleString()} 個，改了 ${j.changed.toLocaleString()} 個`, `${j.scanned.toLocaleString()} looked at, ${j.changed.toLocaleString()} changed`));
  const draw = ({ jobs, now, stale_after: stale }) => {
    const open = jobs.find((j) => j.status === 'queued' || j.status === 'running');
    const repairing = open && open.kind === 'repair';
    const hint = !open ? null
      : open.status === 'queued' && now - open.created_at > 20
        ? tr('還沒有機器接手：確認 portal 那台的 account-agent-jobs 服務在執行。', 'No machine has taken it yet: check that account-agent-jobs is running on the portal\'s host.')
        : open.status === 'running' && now - (open.heartbeat_at || open.started_at || now) > stale
          ? tr('執行的機器有一陣子沒回報了；它恢復後會從頭再跑一次，已經改好的不會重改。', 'The machine doing it has been silent for a while; once it is back it starts over, and what is right already is not changed again.')
          : null;
    const rows = jobs.map((j) => h('tr', null,
      h('td', null, JOB_KIND[j.kind], j.source || j.target ? h('div', { class: 'muted small' }, mono(j.source || j.target)) : null),
      h('td', null, badge(j.cancel_requested && j.status === 'running' ? tr('停止中', 'stopping') : JOB_STATUS[j.status][0], JOB_STATUS[j.status][1])),
      h('td', null, j.status === 'queued' ? '—' : counts(j),
        j.message ? h('div', { class: 'small' }, j.message) : null,
        j.problems.length ? h('details', { class: 'small' }, h('summary', null, tr(`${j.problems.length} 個問題`, `${j.problems.length} problem${j.problems.length > 1 ? 's' : ''}`)),
          h('ul', null, j.problems.map((x) => h('li', null, x)))) : null),
      h('td', { class: 'muted small' }, fmtTime(j.finished_at || j.started_at || j.created_at))));
    body.replaceChildren(...[
      manager && !v.archived_at ? h('div', { class: 'spread' },
        h('p', { class: 'muted' }, tr('修正權限：把這個存放區裡每個檔案和資料夾的群組、權限改成上面設定的樣子，擁有者不動。底下的存放區照它們各自的設定。可以重複按，已經對的不會再改。',
          'Repair permissions: gives every file and folder in this volume the group and access set above; owners stay. Volumes below follow their own settings. It can be run again; what is right already is left alone.')),
        h('div', { class: 'row nowrap' },
          repairing ? h('button', { type: 'button', onclick: () => act(() => api('DELETE', `/jobs/${open.id}`).then(look)) }, tr('停止', 'Stop')) : null,
          h('button', { class: 'primary', type: 'button', disabled: !!open,
            onclick: () => ask({ kind: 'repair' }, tr('已排入修正權限', 'Repair queued')) },
          repairing ? tr(`修正中… ${open.scanned.toLocaleString()}`, `Repairing… ${open.scanned.toLocaleString()}`) : tr('修正權限', 'Repair permissions')))) : null,
      mayImport && !v.archived_at ? h('div', { class: 'spread' },
        h('p', { class: 'muted' }, admin
          ? tr('匯入舊資料夾：把 NAS 上既有的資料夾瞬間搬進這個存放區（同一個 dataset 內改名，不複製）。', 'Import old folder: moves an existing folder of the NAS into this volume at once (a rename within one dataset; nothing is copied).')
          : tr(`匯入舊資料夾：把同一個掛載點（${root}）底下你自己的舊資料夾瞬間搬進這個存放區（改名，不複製）。只能搬擁有者是你自己的資料夾。`, `Import old folder: moves an old folder of yours in the same mount point (${root}) into this volume at once (a rename; nothing is copied). Only a folder you own.`)),
        h('button', { type: 'button', disabled: !!open, onclick: importDialog }, tr('匯入舊資料夾', 'Import old folder'))) : null,
      hint ? h('p', { class: 'notice' }, hint) : null,
      jobs.length ? table([tr('工作', 'Job'), tr('狀態', 'Status'), tr('進度', 'Progress'), tr('時間', 'When')], rows) : null,
    ].filter(Boolean));
    if (wasOpen && !open && jobs[0]) {
      const j = jobs[0];
      toast(`${JOB_KIND[j.kind]}：${JOB_STATUS[j.status][0]}`, j.status === 'done' ? undefined : 'error');
    }
    wasOpen = !!open;
    return !!open;
  };
  async function look(scheduled) {
    clearTimeout(timer);
    // The page was left: stop asking.
    if (scheduled && !box.isConnected) return;
    try {
      if (draw(await api('GET', `/volumes/${v.id}/jobs`))) timer = setTimeout(() => look(true), 2000);
    } catch (e) { body.replaceChildren(h('p', { class: 'muted' }, describe(e))); }
  }
  look();
  return box;
}

/** A volume name from the project's name: a directory name, so no '/' and no leading dot. */
function defaultVolumeName(g) {
  return groupLabel(g).replace(/\//g, '-').replace(/^\.+/, '').trim();
}

async function pageVolume(id) {
  const v = await api('GET', `/volumes/${id}`);
  const s = v.storage;
  const t = await team(s.team_id);
  // A team admin may give a volume to any group; everybody else only needs their own.
  const [groups, templates] = await Promise.all([api('GET', `/teams/${t.id}/groups${teamAdmin(t) ? '' : '?mine=1'}`), api('GET', '/volume-templates').catch(() => [])]);
  // Its group as far as the page knows it: one of mine in full, otherwise the names the server sent.
  const g = v.group_id ? groups.find((x) => x.id === v.group_id) || { id: v.group_id, name: v.group, display_name: v.group_label, kind: 'normal', visibility: null } : null;
  const admin = teamAdmin(t);
  // Its owner and admins manage it; handing it to another group is the owner's.
  const owner = admin || (v.group_id && me.owner_of.includes(v.group_id));
  const manager = owner || (v.group_id && me.admin_of.includes(v.group_id));
  const canChild = canCreateIn(t, { storage: s, volume: v });

  const crumbs = [link('/browse', tr('存放區', 'Volumes')), link(`/browse/${s.id}`, s.name), ...v.crumbs.map((c) => link(`/volumes/${c.id}`, c.name))];
  const pin = h('button', { class: 'small', type: 'button', title: tr('釘選的存放區會出現在總覽', 'Pinned volumes show on the overview'), onclick: async () => {
    try {
      await api(v.pinned ? 'DELETE' : 'PUT', `/volumes/${v.id}/pin`);
      toast(v.pinned ? tr('已取消釘選', 'Unpinned') : tr('已釘選到總覽', 'Pinned to the overview'));
      await refresh();
    } catch (e) { toast(describe(e), 'error'); }
  } }, v.pinned ? tr('★ 已釘選', '★ Pinned') : tr('☆ 釘選', '☆ Pin'));
  const out = [pageHead(v.name, { crumbs, sub: h('span', null, ...whereCell(s, v.path)),
    actions: [v.archived_at ? badge(tr(`已封存 ${fmtTime(v.archived_at)}`, `archived ${fmtTime(v.archived_at)}`), 'danger') : accessBadge(v.access),
      s.mount_id && !v.archived_at ? h('a', { class: 'button', href: '#' + fileLink(s.mount_id, `${s.nfs_path.slice(s.mount_path.length)}/${v.path}`) }, tr('瀏覽檔案', 'Browse files')) : null,
      pin] })];
  out.push(placingBanner());
  const content = [];
  const settings = [];
  const data = [];
  const archive = [];

  const tplName = (key) => (key ? templates.find((x) => x.key === key)?.name ?? key : tr('不用模板', 'no template'));
  content.push(
    panel(tr('概要', 'Summary'), null, h('dl', { class: 'facts' },
      serverPath(s, v.path) ? [h('dt', null, tr('伺服器上的位置', 'On the servers')), h('dd', null, mono(serverPath(s, v.path)), ' ', copyButton(serverPath(s, v.path)))] : null,
      h('dt', null, tr('NAS 位置', 'NAS location')), h('dd', null, mono(nfsTarget(s, v.path))),
      h('dt', null, 'Storage'), h('dd', null, link(`/storages/${s.id}`, s.name)),
      h('dt', null, tr('專案群組', 'Project group')), h('dd', null, g ? link(`/groups/${g.id}`, groupLabel(g)) : '—'),
      h('dt', null, tr('專案群組權限', 'Project group access')), h('dd', null, accessText(v.group_mode, membersMayCreate(v))),
      h('dt', null, tr('其他人', 'Others')), h('dd', null, accessText(v.other_mode, othersMayCreate(v))),
      h('dt', null, tr('下層預設', 'Defaults below')), h('dd', null, tr(`歸 ${CHILD_OWNER[v.child_owner]}；${tplName(v.child_template)}`, `${CHILD_OWNER[v.child_owner]}; ${tplName(v.child_template)}`)),
      h('dt', null, tr('建立時的模板', 'Created with')), h('dd', null, v.template ? tplName(v.template) : '—'))));
  if (manager && !v.archived_at) settings.push(panel(tr('權限', 'Access'), { sub: g && g.kind !== 'user'
      ? tr(`其他人不能高於專案群組權限，也不能超過「${VISIBILITY[g.visibility]}」`, `Others may not exceed the project group's access, nor "${VISIBILITY[g.visibility]}"`)
      : tr('其他人的權限不能高於專案群組權限', 'Others may not exceed the project group\'s access') }, (() => {
      const form = makeForm({
        columns: 1,
        fields: [
          owner ? { name: 'group', label: tr('專案群組', 'Project group'), type: 'select', value: v.group_id,
            options: groups.filter((x) => x.id === v.group_id || admin || me.owner_of.includes(x.id)).map((x) => [x.id, tr(`${groupLabel(x)}（${x.gid}）`, `${groupLabel(x)} (${x.gid})`)]),
            hint: tr('轉給別的群組要兩邊的 owner 都同意：這裡只列出你擁有的群組。轉移後會自動修正權限，讓裡面的檔案改成新群組', 'Handing it over takes the owner of both groups: only groups you own are listed. Permissions are then repaired, so what is in it goes to the new group') } : null,
          { name: 'group_mode', label: tr('專案群組權限', 'Project group access'), type: 'select', value: v.group_mode, options: [['rw', MODE.rw], ['ro', MODE.ro]] },
          { name: 'members_create', label: tr('專案群組成員可建立下層', 'Project group members may create below'), type: 'checkbox', value: membersMayCreate(v) },
          { name: 'other_mode', label: tr('其他人', 'Others'), type: 'select', value: v.other_mode,
            options: [['none', MODE.none], ['ro', MODE.ro], ['rw', MODE.rw]].filter(([m]) => otherCeiling(g).includes(m) || m === v.other_mode) },
          { name: 'others_create', label: tr('其他人（team 內所有人）可建立下層', 'Others (everyone in the team) may create below'), type: 'checkbox', value: othersMayCreate(v),
            hint: CHILD_HINT },
          { name: 'child_owner', label: tr('下層預設歸屬', 'Whose a volume below is by default'), type: 'select', value: v.child_owner,
            options: [['project', CHILD_OWNER.project], ['creator', CHILD_OWNER.creator]],
            hint: tr('分類選「專案群組」；像 preprocessed、adapters 這種每人各放各的，選「建立者自己」', 'A category takes "a project group"; where everybody keeps their own, like preprocessed or adapters, take "the creator themselves"') },
          { name: 'child_template', label: tr('下層預設模板', 'Default template below'), type: 'select', value: v.child_template || '', options: templateOptions(templates, v.child_template),
            hint: tr('在這裡建立下層時預先選好的模板，建立的人可以改。不套模板建出來的下層會沿用這個設定', 'The template preselected when creating below this volume; whoever creates may change it. A volume made without a template passes this setting on') },
        ].filter(Boolean),
        onSubmit: async (f) => {
          const patch = {};
          const policy = childPolicyOf(f);
          if (owner && Number(f.group) !== v.group_id) patch.group = Number(f.group);
          if (f.group_mode !== v.group_mode) patch.group_mode = f.group_mode;
          if (policy !== v.child_policy) patch.child_policy = policy;
          if (f.other_mode !== v.other_mode) patch.other_mode = f.other_mode;
          if (f.child_owner !== v.child_owner) patch.child_owner = f.child_owner;
          if (f.child_template !== (v.child_template || '')) patch.child_template = f.child_template || null;
          if (!Object.keys(patch).length) return toast(tr('沒有變更', 'No changes'));
          await api('PATCH', `/volumes/${v.id}`, patch);
          await refresh();
          toast(patch.group
            ? tr('已轉移；接著會修正權限，裡面的檔案會改成新群組', 'Handed over; permissions are repaired next, so what is in it goes to the new group')
            : tr('已更新；節點下一次同步後生效', 'Updated; takes effect at the next sync of the nodes'));
        },
      });
      wireChildBoxes(form);
      return form;
    })()));

  content.unshift(levelPanel({ t, storage: s, parent: v, groups, templates, canCreate: canChild }));

  if (!v.archived_at && (manager || admin)) data.push(jobsPanel(v, { manager, admin }));

  const up = () => go(v.parent_id ? `/volumes/${v.parent_id}` : `/browse/${s.id}`);
  const trashed = v.archived_at
    ? tr(`在垃圾桶裡（storage 的 ${mono(v.path).textContent}，只有 root 進得去）${v.trash_bytes != null ? `，${sizeText(v.trash_bytes)}` : '，大小計算中'}`,
      `In the trash (${v.path} in the storage, only root can enter)${v.trash_bytes != null ? `, ${sizeText(v.trash_bytes)}` : ', being measured'}`)
    : null;
  const mayRestore = v.archived_at && (admin || (v.group_id && manager));
  if (mayRestore) {
    // Back from the trash, under its old name or another (DESIGN §10.4).
    const parent = v.parent_id ? await api('GET', `/volumes/${v.parent_id}`).catch(() => null) : null;
    const creatorGroup = groups.find((x) => x.kind === 'user' && x.owner_user_id === v.created_by);
    const suggested = v.group_id ?? creatorGroup?.id ?? parent?.group_id ?? groups.find((x) => x.kind !== 'user')?.id;
    const blocked = parent && parent.archived_at ? tr(`上一層 ${parent.name} 也在垃圾桶裡，要先還原它。`, `The parent ${parent.name} is in the trash too; restore it first.`) : null;
    const where = parent ? `${parent.path}/` : '';
    const restoreButton = h('button', { type: 'button', onclick: () => formDialog({
      title: tr(`還原 ${v.name}`, `Restore ${v.name}`), columns: 1, submitText: tr('還原', 'Restore'), intro: blocked,
      fields: [
        { name: 'name', label: tr('名稱', 'Name'), value: v.name, hint: tr(`還原到 ${where}<名稱>；原本的名稱已經有人用了就換一個`, `Goes back to ${where}<name>; take another name if the old one is in use now`) },
        admin ? { name: 'group', label: tr('歸屬', 'Belongs to'), type: 'select', value: suggested,
          options: groups.map((x) => [x.id, x.kind === 'user' ? tr(`${x.name}（user group）`, `${x.name} (user group)`) : x.kind === 'everyone' ? tr(`${x.name}（team 所有人）`, `${x.name} (everybody in the team)`) : tr(`${groupLabel(x)}（專案群組）`, `${groupLabel(x)} (project group)`)]),
          hint: v.group_id ? tr('預設是封存前的群組。換了群組，還原後會接著修正權限，讓裡面的檔案改成新群組', 'Defaults to the group it had. With another group, permissions are repaired right after, so what is in it goes to the new group')
            : tr('原本的群組已經刪除，請選一個。還原後會接著修正權限，讓裡面的檔案改成新群組', 'Its group was deleted since; pick one. Permissions are repaired right after, so what is in it goes to the new group') } : null,
      ].filter(Boolean),
      onSubmit: async (f) => {
        const body = {};
        if (f.name && f.name !== v.name) body.name = f.name;
        if (admin && Number(f.group) !== v.group_id) body.group = Number(f.group);
        const job = await api('POST', `/volumes/${v.id}/restore`, body);
        followJob(v, job, { done: async () => { toast(tr('已還原', 'Restored')); await refresh(); } });
      },
    }) }, tr('還原', 'Restore'));
    archive.push(panel(tr('在垃圾桶裡', 'In the trash'), { sub: tr(`封存於 ${fmtTime(v.archived_at)}；資料都還在`, `Archived ${fmtTime(v.archived_at)}; the data is all still there`) },
      h('p', { class: 'muted' }, trashed),
      h('div', { class: 'spread' },
        h('p', { class: 'muted' }, tr(`還原：目錄搬回原位（或換個名稱），${g ? `回到「${groupLabel(g)}」，` : ''}權限照封存前的設定。${blocked ?? ''}`,
          `Restore: the directory moves back (under another name if you like)${g ? `, to "${groupLabel(g)}"` : ''}, with the access it had before. ${blocked ?? ''}`)),
        restoreButton),
      admin ? h('div', { class: 'spread' },
        h('p', { class: 'muted' }, tr('永久刪除：在 NAS 上刪掉這個目錄和裡面所有的東西，紀錄也一起刪除。不能復原。',
          'Delete for good: the directory and everything in it are deleted on the NAS, and the record with them. This cannot be undone.')),
        h('button', { class: 'danger', type: 'button', onclick: () => confirmAction({
          title: tr(`永久刪除 ${v.name}？`, `Delete ${v.name} for good?`), confirmText: tr('永久刪除', 'Delete for good'), typed: v.name,
          message: tr(`${v.trash_bytes != null ? `${sizeText(v.trash_bytes)} 的資料` : '裡面的資料'}會從 NAS 上刪除，不能復原。底下還有在垃圾桶裡的存放區時要先刪它們。`,
            `${v.trash_bytes != null ? sizeText(v.trash_bytes) : 'The data'} is deleted from the NAS; this cannot be undone. Volumes below it in the trash go first.`),
          onConfirm: async () => {
            const job = await api('POST', `/volumes/${v.id}/purge`, {});
            followJob(v, job, { done: up, gone: () => { toast(tr('已永久刪除', 'Deleted for good')); up(); } });
          },
        }) }, tr('永久刪除', 'Delete for good'))) : null));
    archive.push(jobsPanel(v, { manager, admin }));
  }

  if (manager && !v.archived_at) {
    // A partition is renamed by a team admin only: many depend on its path.
    const mayRename = admin || !!v.parent_id;
    archive.push(panel(tr('改名、移動、刪除、封存', 'Rename, move, remove, archive'), { sub: tr('由掛著 NAS 的那台機器執行，通常一秒內完成', 'Carried out by the machine that mounts the NAS, usually within a second') },
      mayRename ? h('div', { class: 'spread' },
        h('p', { class: 'muted' }, tr('改名：目錄在 NAS 上改名，底下的存放區跟著搬。正在用舊路徑的程式和寫死路徑的腳本要跟著改。',
          'Rename: the directory is renamed on the NAS and the volumes below move along. Programs using the old path, and scripts that spell it out, have to follow.')),
        h('button', { type: 'button', onclick: () => formDialog({
          title: tr(`把 ${v.name} 改名`, `Rename ${v.name}`), columns: 1, submitText: tr('改名', 'Rename'),
          fields: [{ name: 'name', label: tr('新名稱', 'New name'), value: v.name, required: true }],
          onSubmit: async (f) => {
            const job = await api('POST', `/volumes/${v.id}/rename`, { name: f.name });
            followJob(v, job, { done: async () => { toast(tr('已改名', 'Renamed')); await refresh(); } });
          },
        }) }, tr('改名', 'Rename'))) : null,
      mayRename ? h('div', { class: 'spread' },
        h('p', { class: 'muted' }, tr(`移動：搬到 ${s.name} 裡的另一層，底下的存放區跟著搬。在 NAS 上只是改名，不複製，多大都是一瞬間。按下後一層一層點到要放的地方，再按「移到這裡」；那一層要開放你建立存放區。`,
          `Move: to another level of ${s.name}, with the volumes below it. On the NAS this is a rename, nothing is copied, so size does not matter. Press it, open the levels down to where it goes, and press "Move here" there; that level has to let you create volumes.`)),
        h('button', { type: 'button', onclick: () => { placing = { moving: v, group: g }; go(`/browse/${s.id}`); } }, tr('移動', 'Move'))) : null,
      h('div', { class: 'spread' },
        h('p', { class: 'muted' }, tr('刪除：只刪空的存放區（目錄與紀錄），裡面有任何東西就會被拒絕，請改用封存。底下有存放區時要先處理它們。',
          'Remove: only an empty volume (directory and record); anything in it and it is refused, archive it instead. Volumes below it go first.')),
        h('button', { type: 'button', onclick: () => confirmAction({
          title: tr(`刪除 ${v.name}？`, `Remove ${v.name}?`), confirmText: tr('刪除', 'Remove'),
          message: tr('只有空的目錄會被刪除；裡面有東西時什麼都不會發生。', 'Only an empty directory is removed; if anything is in it nothing happens.'),
          onConfirm: async () => {
            const job = await api('POST', `/volumes/${v.id}/remove`, {});
            followJob(v, job, { done: up, gone: () => { toast(tr('已刪除', 'Removed')); up(); } });
          },
        }) }, tr('刪除', 'Remove'))),
      h('div', { class: 'spread' },
        h('p', { class: 'muted' }, tr('封存：目錄連同資料搬進 storage 的垃圾桶（只有 root 進得去），名稱立刻可以再用。之後可以還原；只有 team admin 能永久刪除。要先封存底下的每一層。',
          'Archive: the directory goes, data and all, into the storage\'s trash (only root can enter) and the name is free at once. It can be restored later; only a team admin deletes it for good. Everything below must be archived first.')),
        h('button', { class: 'danger', type: 'button', onclick: () => confirmAction({
          title: tr(`封存 ${v.path}？`, `Archive ${v.path}?`),
          message: tr('目錄會搬進垃圾桶，所有人立刻都進不去。之後這個群組的 owner、admins 或 team admin 可以還原。',
            'The directory moves into the trash and nobody can get in any more. The owner or admins of its group, or a team admin, can restore it later.'),
          confirmText: tr('封存', 'Archive'), typed: v.name,
          onConfirm: async () => {
            const job = await api('DELETE', `/volumes/${v.id}`);
            followJob(v, job, { done: async () => { toast(tr('已封存', 'Archived')); await refresh(); } });
          },
        }) }, tr('封存', 'Archive')))));
  }
  out.push(tabbed(`volume:${v.id}`, [
    ['content', tr('內容', 'Contents'), content],
    ['settings', tr('權限與設定', 'Access & settings'), settings],
    ['data', tr('匯入與修正權限', 'Import & repair'), data],
    ['archive', v.archived_at ? tr('垃圾桶', 'Trash') : tr('改名、移動與封存', 'Rename, move & archive'), archive],
  ]));
  return h('div', { class: 'page' }, ...out);
}

// ---- storage ---------------------------------------------------------------------------

async function pageStorage(id) {
  const s = await api('GET', `/storages/${id}`);
  const t = await team(s.team_id);
  const templates = await api('GET', '/volume-templates').catch(() => []);
  const orgLevel = orgAdmin(t.org_id);
  const admin = teamAdmin(t);
  const out = [pageHead(s.name, { crumbs: [link(`/teams/${t.id}`, t.name), link(`/teams/${t.id}/storages`, 'Storage')],
    sub: h('span', null, mono(`${s.nfs_host}:${s.nfs_path}`), s.server_path ? tr(` · 伺服器上在 ${s.server_path}`, ` · on the servers at ${s.server_path}`) : null, s.mount_path
      ? tr(` · 掛載點 ${s.mount_path}：可以從那裡遷移舊資料`, ` · mount point ${s.mount_path}: old data can be migrated from there`)
      : tr(' · 沒有掛載點涵蓋它：只有 team admin 能匯入舊資料', ' · no mount point covers it: only team admins import old data')) }),
    panel(tr('存放區', 'Volumes'), { sub: tr(`${s.volume_count} 個使用中${s.archived_count ? `、${s.archived_count} 個已封存` : ''}`, `${s.volume_count} in use${s.archived_count ? `, ${s.archived_count} archived` : ''}`),
      actions: h('a', { class: 'button primary', href: `#/browse/${s.id}` }, tr('瀏覽與建立', 'Browse & create')) },
      h('p', { class: 'muted' }, tr('存放區在「存放區」頁一層一層瀏覽、搜尋與建立；這一頁只放 storage 本身的設定。', 'Volumes are browsed, searched and created level by level on the Volumes page; this page holds the settings of the storage itself.')))];
  if (admin && s.archived_count) {
    // What is in the trash, biggest first: what to purge when space runs short.
    const found = await api('GET', `/storages/${s.id}/volumes?q=.trash/&archived=1&limit=200`).catch(() => ({ items: [] }));
    const items = (found.items || []).filter((x) => x.archived_at).sort((a, b) => (b.trash_bytes ?? -1) - (a.trash_bytes ?? -1));
    out.push(panel(tr('垃圾桶', 'Trash'), { flush: true, sub: tr(`已封存的存放區，資料在 ${s.nfs_path}/.trash。點進去可以還原或永久刪除`, `Archived volumes; their data is in ${s.nfs_path}/.trash. Open one to restore it or delete it for good`) },
      table([tr('存放區', 'Volume'), tr('專案群組', 'Project group'), tr('封存於', 'Archived'), { label: tr('大小', 'Size'), class: 'num' }],
        items.map((x) => rowLink(`/volumes/${x.id}`, h('td', null, link(`/volumes/${x.id}`, x.name), h('div', { class: 'muted small' }, mono(x.path))),
          h('td', null, x.group_label || x.group || '—'), h('td', null, fmtTime(x.archived_at)),
          h('td', { class: 'num' }, x.trash_bytes != null ? sizeText(x.trash_bytes) : tr('計算中', 'measuring')))),
        tr('垃圾桶是空的。', 'The trash is empty.'))));
  }
  if (admin) {
    out.push(panel(tr('第一層', 'The top level'), { sub: tr('誰能直接在這個 storage 底下建立存放區。預設只有 team admin：先建好 Dataset、Models 這些分區，再在分區或分類上開放',
      'Who may create volumes directly in this storage. Team admins only by default: lay out partitions such as Dataset and Models first, then open those or their categories') }, makeForm({
      columns: 1,
      fields: [
        { name: 'everyone', label: tr('team 內所有人都可以在第一層建立', 'Everyone in the team may create at the top level'), type: 'checkbox', value: s.child_policy === 'everyone' },
        { name: 'child_template', label: tr('第一層的預設模板', 'Default template at the top level'), type: 'select', value: s.child_template || '', options: templateOptions(templates, s.child_template) },
      ],
      onSubmit: async (f) => {
        const patch = {};
        const policy = f.everyone ? 'everyone' : 'managers';
        if (policy !== s.child_policy) patch.child_policy = policy;
        if (f.child_template !== (s.child_template || '')) patch.child_template = f.child_template || null;
        if (!Object.keys(patch).length) return toast(tr('沒有變更', 'No changes'));
        await api('PATCH', `/storages/${s.id}`, patch);
        await refresh();
        toast(tr('已儲存', 'Saved'));
      },
    })));
  }
  if (orgLevel) {
    out.push(h('div', { class: 'grid2' },
      panel(tr('設定', 'Settings'), { sub: tr('改位址或路徑只改 portal 的紀錄，NAS 上的資料不會搬', 'Changing the address or path only changes the portal\'s record; no data on the NAS is moved') }, makeForm({
        columns: 1,
        fields: [
          { name: 'name', label: tr('名稱', 'Name'), value: s.name },
          { name: 'nfs_host', label: tr('NAS 位址', 'NAS address'), value: s.nfs_host },
          { name: 'nfs_path', label: tr('NAS 上的路徑', 'Path on the NAS'), value: s.nfs_path },
          { name: 'server_path', label: tr('伺服器上的路徑', 'Path on the servers'), value: s.server_path || '', placeholder: '/data/nas07',
            hint: tr('使用者在伺服器上哪裡找得到它；每個存放區都會顯示對應的位置，例如 /data/nas07/Dataset/Audio。留空表示不顯示',
              'Where people find it on the servers; every volume shows its place there, e.g. /data/nas07/Dataset/Audio. Empty: not shown') },
        ],
        onSubmit: async (v) => {
          const patch = {};
          for (const k of ['name', 'nfs_host', 'nfs_path']) if (v[k] !== s[k]) patch[k] = v[k];
          if (v.server_path.trim() !== (s.server_path || '')) patch.server_path = v.server_path.trim() || null;
          if (!Object.keys(patch).length) return toast(tr('沒有變更', 'No changes'));
          await api('PATCH', `/storages/${s.id}`, patch);
          await refresh();
          toast(tr('已儲存', 'Saved'));
        },
      })),
      h('div', { class: 'stack' },
        panel('storage token', { sub: tr('給 NAS 上的 portal-nasd（尚未實作）', 'For portal-nasd on the NAS (not implemented yet)') }, h('div', { class: 'spread' },
          h('span', { class: 'muted' }, tr('在 team 的「機器 token」頁撤銷。', 'Revoke it on the team\'s Machine tokens tab.')),
          h('button', { type: 'button', onclick: () => formDialog({
            title: tr('簽發 storage token', 'Issue storage token'), columns: 1, fields: [{ name: 'name', label: tr('名稱', 'Name'), required: true, value: s.name }], submitText: tr('簽發', 'Issue'),
            onSubmit: async (v) => {
              const r = await api('POST', `/storages/${s.id}/tokens`, { name: v.name });
              secretDialog(tr(`${r.name} 的 storage token`, `Storage token for ${r.name}`), r.token, tr('只顯示這一次。', 'Shown only this once.'));
            },
          }) }, tr('簽發', 'Issue')))),
        panel(tr('刪除 storage', 'Delete storage'), null, h('div', { class: 'spread' },
          h('span', { class: 'muted' }, tr('所有存放區都封存後才能刪；封存的紀錄會一起刪掉。', 'Possible only once all volumes are archived; the archived records are deleted with it.')),
          h('button', { class: 'danger', type: 'button', onclick: () => confirmAction({
            title: tr(`刪除 ${s.name}？`, `Delete ${s.name}?`), message: tr('NAS 上的資料不會被刪，但 portal 不再管理它。', 'The data on the NAS is not deleted, but the portal no longer manages it.'),
            confirmText: tr('刪除', 'Delete'), typed: s.name,
            onConfirm: async () => {
              await api('DELETE', `/storages/${s.id}`);
              toast(tr('已刪除 storage', 'Storage deleted'));
              go(`/teams/${t.id}/storages`);
            },
          }) }, tr('刪除', 'Delete')))))));
  }
  return h('div', { class: 'page' }, ...out);
}

// ---- accounts --------------------------------------------------------------------------

async function pageAccounts() {
  const list = await api('GET', '/accounts');
  const rows = list.map((a) => h('tr', null,
    h('td', null, mono(a.login)),
    h('td', null, a.display_name || ''),
    h('td', null, h('div', { class: 'chips' }, a.is_system_admin ? badge('system admin', 'accent') : null,
      a.disabled_at ? badge(tr(`已停用（${fmtTime(a.disabled_at)}）`, `disabled (${fmtTime(a.disabled_at)})`), 'danger') : null)),
    h('td', { class: 'actions' },
      h('button', { class: 'small', type: 'button', onclick: () => formDialog({
        title: tr(`編輯 ${a.login}`, `Edit ${a.login}`), columns: 1,
        fields: [
          { name: 'display_name', label: tr('顯示名稱', 'Display name'), value: a.display_name },
          { name: 'is_system_admin', label: 'system admin', type: 'checkbox', value: a.is_system_admin, hint: tr('可以管理一切', 'Can manage everything') },
        ],
        onSubmit: async (v) => {
          const patch = {};
          if (v.display_name !== a.display_name) patch.display_name = v.display_name;
          if (v.is_system_admin !== a.is_system_admin) patch.is_system_admin = v.is_system_admin;
          if (Object.keys(patch).length) await api('PATCH', `/accounts/${a.id}`, patch);
          if (a.id === me.account.id) await loadMe();
          await refresh();
        },
      }) }, tr('編輯', 'Edit')), ' ',
      h('button', { class: 'small', type: 'button', onclick: () => formDialog({
        title: tr(`重設 ${a.login} 的密碼`, `Reset the password of ${a.login}`),
        intro: tr('portal 登入密碼和他綁定的節點帳號密碼一起改成這個；節點下一次同步後生效，他現在的登入都會被登出。',
          'Sets the portal sign-in password and the password of the node accounts linked to it alike; the nodes take it at their next sync, and every session of the account ends.'), columns: 1,
        fields: [{ name: 'password', label: tr('新密碼', 'New password'), type: 'password', autocomplete: 'new-password' },
          { name: 'revoke', label: tr('也移除他的 passkey', 'Remove their passkeys too'), type: 'checkbox', value: true,
            hint: tr('帳號可能被別人用過時要勾：不然對方加的 passkey 還能登入', 'Tick it when somebody else may have got in: a passkey they added would still sign in') }],
        submitText: tr('重設', 'Reset'),
        onSubmit: async (v) => {
          await api('PUT', `/accounts/${a.id}/password`, { password: v.password, revoke_passkeys: v.revoke });
          toast(tr('已重設', 'Reset done'));
        },
      }) }, tr('重設密碼', 'Reset password')), ' ',
      a.id === me.account.id ? null : a.disabled_at
        ? h('button', { class: 'small', type: 'button', onclick: () => confirmAction({
          title: tr(`重新啟用 ${a.login}？`, `Enable ${a.login} again?`),
          message: tr('可以再登入 portal；連結的節點帳號回到各自的鎖定設定，節點約一秒內同步。',
            'It may sign in to the portal again; the node accounts linked to it go back to their own lock setting, on the nodes within about a second.'),
          confirmText: tr('啟用', 'Enable'),
          onConfirm: () => act(() => api('PATCH', `/accounts/${a.id}`, { disabled: false }), tr('已啟用', 'Enabled')),
        }) }, tr('啟用', 'Enable'))
        : h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
          title: tr(`停用 ${a.login}？`, `Disable ${a.login}?`),
          message: tr('不能再登入 portal（密碼與 passkey 都不行），現在的登入全部登出；連結的節點帳號約一秒內在節點上鎖住，GPU 與 NAS 掛載也一起拿掉。檔案、專案群組與設定都不動，重新啟用就恢復。',
            'It can no longer sign in to the portal (neither password nor passkey), and every session of it ends; the node accounts linked to it are locked on the nodes within about a second, and lose their GPUs and NAS mounts. Files, project groups and settings stay; enabling it again brings it all back.'),
          confirmText: tr('停用', 'Disable'),
          onConfirm: () => act(() => api('PATCH', `/accounts/${a.id}`, { disabled: true }), tr('已停用', 'Disabled')),
        }) }, tr('停用', 'Disable')), ' ',
      a.id === me.account.id ? null : h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
        title: tr(`刪除 ${a.login}？`, `Delete ${a.login}?`), message: tr('連結的 user 會變成未綁定，節點上的帳號不受影響。', 'Linked users become unlinked; accounts on the nodes are not affected.'),
        confirmText: tr('刪除', 'Delete'), typed: a.login,
        onConfirm: () => act(() => api('DELETE', `/accounts/${a.id}`), tr('已刪除', 'Deleted')),
      }) }, tr('刪除', 'Delete')))));
  const create = h('button', { class: 'primary', type: 'button', onclick: () => formDialog({
    title: tr('建立 portal 帳號', 'Create portal account'), intro: tr('portal 帳號用來登入這個網站；節點上的 user 在 team 頁建立後再綁定。',
      'A portal account signs in to this site; users on the nodes are created on a team\'s page and linked afterwards.'),
    fields: [
      { name: 'login', label: tr('登入名稱', 'Login'), required: true },
      { name: 'display_name', label: tr('顯示名稱', 'Display name') },
      { name: 'password', label: tr('密碼', 'Password'), type: 'password', autocomplete: 'new-password', wide: true },
      { name: 'is_system_admin', label: 'system admin', type: 'checkbox', value: false, wide: true },
    ],
    submitText: tr('建立', 'Create'),
    onSubmit: async (v) => {
      const body = { login: v.login, display_name: v.display_name, is_system_admin: v.is_system_admin };
      if (v.password) body.password = v.password;
      await api('POST', '/accounts', body);
      toast(tr(`已建立 ${v.login}`, `Created ${v.login}`));
      await refresh();
    },
  }) }, tr('建立帳號', 'Create account'));
  return h('div', { class: 'page' },
    pageHead(tr('portal 帳號', 'Portal accounts'), { sub: tr('登入這個網站的身分。一個帳號可以連結多個 team 的 user。',
      'Identities that sign in to this site. One account can be linked to users in several teams.'), actions: create }),
    panel(null, { flush: true }, table([tr('登入名稱', 'Login'), tr('顯示名稱', 'Display name'), tr('角色與狀態', 'Role and state'), ''], rows)));
}

// ---- templates -------------------------------------------------------------------------

async function pageTemplates() {
  const list = await api('GET', '/volume-templates');
  const editable = isSys() || me.org_admin_of.length > 0;
  const edit = (tpl) => formDialog({
    title: tpl ? tr(`編輯模板 ${tpl.key}`, `Edit template ${tpl.key}`) : tr('新增模板', 'New template'), columns: 1,
    intro: tr('改模板只影響之後建立的存放區。subs 是連同建立的下層，可以再往下巢狀；children 讓其他人在那一層建立自己的：create 是 members 或 everyone，owner 是 project 或 creator。',
      'Changing a template only affects volumes created afterwards. subs are the volumes created below, and may nest; children lets others create their own at that level: create is members or everyone, owner is project or creator.'),
    fields: [{ name: 'spec', label: 'JSON', type: 'textarea', rows: 18, value: JSON.stringify(tpl || {
      key: 'new-kind', name: tr('新模板', 'New template'), group_mode: 'rw',
      subs: [{ name: 'shared', group_mode: 'rw', children: { create: 'everyone', owner: 'creator' } }],
    }, null, 2) }],
    onSubmit: async (v) => {
      let spec;
      try { spec = JSON.parse(v.spec); } catch (e) { throw new Error(tr(`JSON 格式錯誤：${e.message}`, `Invalid JSON: ${e.message}`)); }
      await api('PUT', `/volume-templates/${encodeURIComponent(spec.key)}`, spec);
      toast(tr('已儲存模板', 'Template saved'));
      await refresh();
    },
  });
  const subList = (subs) => h('div', { class: 'stack tight' }, subs.map((x) => h('div', null,
    mono(x.name + '/'), tr(` — 專案群組${MODE[x.group_mode]}`, ` — project group ${MODE[x.group_mode]}`),
    x.children ? h('span', { class: 'muted small' }, tr(`；${POLICY[x.children.create]}可建立下層，歸${CHILD_OWNER[x.children.owner || 'project']}`,
      `; ${POLICY[x.children.create]} may create below, for ${CHILD_OWNER[x.children.owner || 'project']}`)) : null,
    x.subs && x.subs.length ? h('div', { class: 'indent' }, subList(x.subs)) : null)));
  const cards = list.map((tpl) => panel(tpl.name, {
    sub: mono(tpl.key),
    actions: editable ? [h('button', { class: 'small', type: 'button', onclick: () => edit(tpl) }, tr('編輯', 'Edit')),
      h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
        title: tr(`刪除模板 ${tpl.key}？`, `Delete template ${tpl.key}?`), message: tr('既有的存放區不受影響；把它設成預設模板的地方會變成不套模板。', 'Existing volumes are not affected; places that have it as their default template fall back to none.'), confirmText: tr('刪除', 'Delete'),
        onConfirm: () => act(() => api('DELETE', `/volume-templates/${encodeURIComponent(tpl.key)}`), tr('已刪除模板', 'Template deleted')),
      }) }, tr('刪除', 'Delete'))] : null,
  },
  h('dl', { class: 'facts' },
    h('dt', null, tr('專案群組權限', 'Project group access')), h('dd', null, MODE[tpl.group_mode]),
    h('dt', null, tr('連同建立', 'Brings along')), h('dd', null, tpl.subs.length ? subList(tpl.subs) : MODE.none))));
  return h('div', { class: 'page' },
    pageHead(tr('存放區模板', 'Volume templates'), { sub: tr('模板決定建立存放區時連同建立哪些下層、各自的權限；放在哪裡由建立的位置決定。其他人的權限照專案群組的可見度。',
      'A template says which volumes are created below a new one and with what access; where it goes is wherever it is created. What others get follows the project group\'s visibility.'),
      actions: editable ? h('button', { class: 'primary', type: 'button', onclick: () => edit(null) }, tr('新增模板', 'New template')) : null }),
    h('div', { class: 'grid2' }, cards));
}

// ---- audit -----------------------------------------------------------------------------

async function pageAudit() {
  return h('div', { class: 'page' }, pageHead(tr('稽核紀錄', 'Audit log'), { sub: tr('你管理範圍內的每一筆寫入。', 'Every write within what you manage.') }), await auditView({}));
}

async function auditView({ team: teamId }) {
  const accounts = isSys() ? await api('GET', '/accounts').catch(() => []) : [];
  const who = new Map(accounts.map((a) => [a.id, a.login]));
  const body = h('tbody');
  const more = h('button', { type: 'button' }, tr('載入更早的紀錄', 'Load older entries'));
  let before = null;
  const load = async () => {
    const q = new URLSearchParams({ limit: '100' });
    if (teamId) q.set('team', teamId);
    if (before) q.set('before', before);
    const rows = await api('GET', `/audit?${q}`);
    for (const e of rows) {
      const detail = e.detail == null ? '' : JSON.stringify(e.detail);
      body.append(h('tr', null,
        h('td', { class: 'small' }, fmtTime(e.at)),
        h('td', null, e.account_id ? who.get(e.account_id) ?? `#${e.account_id}` : h('span', { class: 'faint' }, tr('系統', 'system'))),
        h('td', null, mono(e.action)),
        h('td', null, e.target || ''),
        h('td', { class: 'small muted', title: detail }, detail.length > 90 ? detail.slice(0, 90) + '…' : detail)));
    }
    if (rows.length) before = rows[rows.length - 1].id;
    more.hidden = rows.length < 100;
    if (!body.children.length) body.append(h('tr', null, h('td', { colspan: 5, class: 'empty' }, tr('沒有紀錄。', 'No entries.'))));
  };
  more.addEventListener('click', () => load().catch((e) => toast(describe(e), 'error')));
  await load();
  return panel(null, { flush: true },
    h('div', { class: 'table-wrap' }, h('table', null,
      h('thead', null, h('tr', null, [tr('時間', 'Time'), tr('誰', 'Who'), tr('動作', 'Action'), tr('對象', 'Target'), tr('細節', 'Detail')].map((x) => h('th', null, x)))), body)),
    h('div', { class: 'panel-body' }, more));
}

// ---- 匯入（DESIGN §5） -----------------------------------------------------------------

const ACTION = {
  create: tr('建立', 'create'), skip: tr('略過', 'skip'), update: tr('覆寫基本資料', 'overwrite profile'), update_password: tr('只覆寫密碼', 'overwrite password only'),
  update_all: tr('全部覆寫（含 uid）', 'overwrite all (uid included)'), remap_to_uid: tr('建立（主要群組改成自己的）', 'create (primary group becomes their own)'),
};
const CLASS = {
  new: [tr('新的', 'new'), 'ok'], conflict: [tr('已存在', 'exists'), 'warn'], skipped_out_of_range: [tr('範圍外', 'out of range'), null],
  orphan_shadow: [tr('只有 shadow', 'shadow only'), null], invalid: [tr('不合規則', 'invalid'), 'danger'], duplicate: [tr('重複', 'duplicate'), 'warn'],
};
const SHEET_FIELDS = [
  ['', tr('忽略', 'ignore')], ['username', 'Username'], ['full_name', tr('姓名', 'Full name')], ['student_id', tr('學號', 'Student ID')], ['phone', tr('電話', 'Phone')], ['email', 'Email'],
  ...CONTACTS.map(([k, label]) => ['extra.' + k, label]),
  ['admin_extra.note', tr('備註（管理者）', 'Note (admin)')], ['admin_extra.submitted_at', tr('表單時間（管理者）', 'Form time (admin)')],
  ['admin_extra.expire_at', tr('到期日（管理者，只記錄）', 'Expiry date (admin, record only)')], ['admin_extra.vpn', tr('VPN（管理者）', 'VPN (admin)')],
];
const SHEET_EXAMPLE = 'Username\tYour Name\tYour Student ID\tPhone number\tLine ID\tLine Display Name\tFacebook ID\tTelegram ID\tWhatsapp ID\t電子郵件地址\tNote\t時間戳記';

function pasteBox(name, rows, placeholder) {
  const ta = h('textarea', { name, rows, placeholder, spellcheck: 'false', autocomplete: 'off', autocorrect: 'off', autocapitalize: 'off', wrap: 'off' });
  // A dropped file is read into the same box; nothing is uploaded (§5.1).
  ta.addEventListener('dragover', (ev) => ev.preventDefault());
  ta.addEventListener('drop', (ev) => {
    const file = ev.dataTransfer?.files?.[0];
    if (!file || ta.readOnly) return;
    ev.preventDefault();
    const reader = new FileReader();
    reader.onload = () => { ta.value = String(reader.result); ta.dispatchEvent(new Event('input')); };
    reader.readAsText(file);
  });
  return ta;
}

function importView(t) {
  const st = { source: 'sheet', plan: null, input: null, columns: {}, showSkipped: false };
  const boxes = {
    sheet: pasteBox('sheet', 10, tr(`在 Google 試算表選取含標題列的範圍，複製後貼在這裡。標題例如：\n${SHEET_EXAMPLE}`,
      `In Google Sheets select a range including the header row, copy it and paste it here. Headers such as:\n${SHEET_EXAMPLE}`)),
    passwd: pasteBox('passwd', 7, tr('cat /etc/passwd 的內容，整份貼上即可；系統帳號會自動略過', 'Output of cat /etc/passwd; paste the whole file, system accounts are skipped automatically')),
    shadow: pasteBox('shadow', 7, tr('sudo cat /etc/shadow 的內容（選填；沒有的話，匯入的 user 沒有密碼）', 'Output of sudo cat /etc/shadow (optional; without it imported users have no password)')),
    group: pasteBox('group', 5, tr('cat /etc/group 的內容（選填）', 'Output of cat /etc/group (optional)')),
  };
  const target = h('select', { 'aria-label': tr('匯入目標', 'Import target') },
    h('option', { value: 'user_only' }, tr('只建 User', 'Users only')),
    h('option', { value: 'account_and_user' }, tr('同時建 portal 帳號並綁定（login = username）', 'Also create and link portal accounts (login = username)')));
  // Where new users' uids come from: the lowest free uid, or a column of the sheet (the old
  // roster used the student id). Filled from the pasted header row.
  const uidSel = h('select', { 'aria-label': tr('uid 來源', 'uid source') });
  const headerCells = () => {
    const first = boxes.sheet.value.split(/\r?\n/, 1)[0] || '';
    const sep = !first.includes('\t') && first.includes(',') ? ',' : '\t';
    return [...new Set(first.split(sep).map((c) => c.trim().replace(/^"(.*)"$/, '$1')).filter(Boolean))];
  };
  let shownHeads = null;
  const fillUidSel = () => {
    const keep = uidSel.value;
    const heads = headerCells();
    if (shownHeads === heads.join('\t')) return;
    shownHeads = heads.join('\t');
    uidSel.replaceChildren(h('option', { value: '' }, tr('自動分配（team 範圍內最小的空號）', 'Automatic (lowest free number in the team\'s range)')),
      ...heads.map((c) => h('option', { value: c, selected: c === keep }, tr(`用「${c}」欄`, `Column "${c}"`))));
    if (!heads.includes(keep)) uidSel.value = '';
  };
  fillUidSel();
  for (const ev of ['input', 'change']) boxes.sheet.addEventListener(ev, fillUidSel);
  uidSel.addEventListener('focus', fillUidSel);
  const tabSheet = h('a', { href: '#', class: 'active' }, tr('試算表', 'Spreadsheet'));
  const tabPosix = h('a', { href: '#' }, 'passwd / shadow / group');
  const sheetPane = h('div', { class: 'stack tight' }, h('label', { class: 'field' }, h('span', null, tr('試算表（TSV，第一列是標題）', 'Spreadsheet (TSV, first row is the header)')), boxes.sheet),
    h('p', { class: 'muted small' }, tr('欄位依標題名稱對應，順序不拘。空白、「無」、「-」視為沒填，不會覆寫現值。Username 只差在大寫時會轉成小寫，home 保留原本的大小寫。',
      'Columns are matched by header name, in any order. Blank, "無" and "-" count as not filled in and do not overwrite current values. A username that differs only in case is lower-cased; home keeps its original case.')),
    h('label', { class: 'field' }, h('span', null, tr('新 user 的 uid', 'uid of new users')), uidSel,
      h('small', null, tr('選某一欄時：那一欄空白的列不建立；同一個 uid 出現在多列時只能選一列，預設用上面那列。uid 必須在 team 的 uid 範圍內。',
        'With a column chosen: rows where it is blank are not created; when the same uid appears in several rows only one can be chosen, the upper one by default. The uid must be in the team\'s uid range.'))));
  const posixPane = h('div', { class: 'stack tight', hidden: true },
    h('div', { class: 'fields' },
      h('label', { class: 'field' }, h('span', null, '/etc/passwd'), boxes.passwd),
      h('label', { class: 'field' }, h('span', null, '/etc/shadow'), boxes.shadow),
      h('label', { class: 'field wide' }, h('span', null, tr('/etc/group（選填）', '/etc/group (optional)')), boxes.group)),
    h('p', { class: 'muted small' }, tr('貼上的內容只在預覽與匯入時送到 server，不會被保存；回應裡也不含 hash。',
      'What you paste is sent to the server only for preview and import and is not stored; responses contain no hashes.')));
  const previewBtn = h('button', { class: 'primary', type: 'button' }, tr('預覽', 'Preview'));
  const editBtn = h('button', { type: 'button', hidden: true }, tr('修改內容', 'Edit input'));
  const out = h('div', { class: 'stack' });

  const setSource = (src) => {
    if (st.plan) return;
    st.source = src;
    tabSheet.classList.toggle('active', src === 'sheet');
    tabPosix.classList.toggle('active', src === 'posix');
    sheetPane.hidden = src !== 'sheet';
    posixPane.hidden = src !== 'posix';
  };
  tabSheet.addEventListener('click', (ev) => { ev.preventDefault(); setSource('sheet'); });
  tabPosix.addEventListener('click', (ev) => { ev.preventDefault(); setSource('posix'); });

  const lock = (on) => {
    for (const b of Object.values(boxes)) b.readOnly = on;
    target.disabled = on;
    uidSel.disabled = on;
    previewBtn.hidden = on;
    editBtn.hidden = !on;
  };
  const input = () => st.source === 'sheet'
    ? { source: 'sheet', sheet: boxes.sheet.value, columns: st.columns, ...(uidSel.value ? { uid_column: uidSel.value } : {}), target: target.value }
    : { source: 'posix', passwd: boxes.passwd.value, shadow: boxes.shadow.value, group: boxes.group.value, target: target.value };

  const preview = async () => {
    const inp = input();
    if (inp.source === 'sheet' ? !inp.sheet.trim() : !inp.passwd.trim() && !inp.group.trim()) {
      return toast(tr('先貼上內容', 'Paste something first'), 'error');
    }
    previewBtn.disabled = true;
    try {
      st.plan = await api('POST', `/teams/${t.id}/import/preview`, inp);
      st.input = inp;
      lock(true);
      draw();
    } catch (e) {
      toast(describe(e), 'error');
    } finally {
      previewBtn.disabled = false;
    }
  };
  previewBtn.addEventListener('click', preview);
  editBtn.addEventListener('click', () => {
    st.plan = null;
    lock(false);
    out.replaceChildren();
  });

  const draw = () => {
    const plan = st.plan;
    const parts = [];
    let mapping = null;
    if (plan.parse_errors.length) {
      parts.push(panel(tr('解析錯誤', 'Parse errors'), { flush: true, sub: tr('這些行沒有被讀進來，其他行不受影響', 'These lines were not read; other lines are not affected') },
        table([tr('來源', 'Source'), tr('行', 'Line'), tr('原因', 'Reason')], plan.parse_errors.map((e) => h('tr', null, h('td', null, e.file), h('td', { class: 'num' }, e.line), h('td', null, e.reason))))));
    }
    if (plan.columns.length) {
      const rows = plan.columns.map((c) => {
        const opts = [...SHEET_FIELDS];
        if (c.field && !opts.some(([v]) => v === c.field)) opts.push([c.field, c.field]);
        opts.push(['__custom', tr('其他 extra 欄位…', 'Other extra field…')]);
        const sel = h('select', { 'aria-label': tr(`${c.header} 對應到`, `${c.header} maps to`) }, opts.map(([v, label]) => h('option', { value: v, selected: (c.field ?? '') === v }, label)));
        sel.addEventListener('change', async () => {
          let v = sel.value;
          if (v === '__custom') {
            const key = (prompt(tr('存到 extra 的哪個 key？（小寫英數與 _）', 'Which extra key should it go to? (lower-case letters, digits and _)')) || '').trim();
            if (!key) { sel.value = c.field ?? ''; return; }
            v = 'extra.' + key;
          }
          st.columns = { ...st.columns, [c.header]: v || 'ignore' };
          st.plan = null;
          await preview();
        });
        return h('tr', null, h('td', null, c.header || h('span', { class: 'faint' }, tr('（空白標題）', '(blank header)'))), h('td', null, sel),
          h('td', null, c.field ? (c.overridden ? badge(tr('手動', 'manual'), 'accent') : badge(tr('自動', 'auto'))) : badge(tr('忽略', 'ignored'))));
      });
      const ignored = plan.columns.filter((c) => !c.field).length;
      mapping = h('details', { class: 'panel', open: ignored > 0 || Object.keys(st.columns).length > 0 },
        h('summary', { class: 'panel-head' }, h('h2', null, tr('欄位對應', 'Column mapping')),
          h('span', { class: 'sub' }, tr(`${plan.columns.length} 欄${ignored ? `，${ignored} 欄沒有對應（會忽略）` : '，全部認得'}；改了就重新預覽`,
            `${plan.columns.length} columns${ignored ? `, ${ignored} not mapped (ignored)` : ', all recognized'}; changing one previews again`))),
        table([tr('試算表標題', 'Spreadsheet header'), tr('存到', 'Stored as'), ''], rows));
    }

    const selects = new Map();
    // Rows that name the same user or uid: choosing one sets the others to skip.
    const exclusive = (id) => {
      const it = plan.items.find((i) => i.id === id);
      if (!it || selects.get(id)?.value === 'skip') return;
      for (const other of it.exclusive_with || []) {
        const sel = selects.get(other);
        if (sel && sel.value !== 'skip') { sel.value = 'skip'; toast(tr(`${other} 改成略過：和 ${id} 只能選一個`, `${other} set to skip: only one of it and ${id} can be chosen`)); }
      }
    };
    const conflictOptions = [...new Set(plan.items.filter((i) => i.classification === 'conflict').flatMap((i) => i.options))].filter((o) => o !== 'skip');
    const rows = [];
    for (const it of plan.items) {
      const [label, kind] = CLASS[it.classification] || [it.classification, null];
      let control = h('span', { class: 'faint' }, '—');
      if (it.selectable) {
        const sel = h('select', { 'aria-label': tr(`${it.id} 的動作`, `Action for ${it.id}`) }, it.options.map((o) => h('option', { value: o, selected: o === it.action }, ACTION[o] || o)));
        selects.set(it.id, sel);
        sel.addEventListener('change', () => exclusive(it.id));
        control = sel;
      }
      const notes = [
        ...it.problems.map((p) => h('div', { class: 'small' }, p)),
        ...it.diff.map((d) => h('div', { class: 'small muted' }, tr(`${d.field}：${d.old ?? '（空）'} → ${d.new ?? '（空）'}`, `${d.field}: ${d.old ?? '(empty)'} → ${d.new ?? '(empty)'}`))),
        it.members.length ? h('div', { class: 'small muted' }, tr(`成員：${it.members.join('、')}`, `Members: ${it.members.join(', ')}`)) : null,
        it.creates_account ? h('div', { class: 'small muted' }, tr(`會建立 portal 帳號 ${it.username}`, `Creates portal account ${it.username}`)) : null,
        it.hash ? h('div', { class: 'small muted' }, it.hash.scheme ? tr(`密碼：${it.hash.scheme}${it.hash.locked ? '（鎖定）' : ''}`, `Password: ${it.hash.scheme}${it.hash.locked ? ' (locked)' : ''}`) : tr('沒有密碼', 'No password')) : null,
      ];
      const row = h('tr', null,
        h('td', { class: 'small muted' }, it.id),
        h('td', null, it.username ? mono(it.username) : h('span', { class: 'faint' }, tr('（空白）', '(blank)')), it.kind === 'group' ? h('span', { class: 'muted small' }, tr(' 群組', ' group')) : null),
        h('td', { class: 'num' }, it.uid ?? it.gid ?? ''),
        h('td', null, it.full_name || ''),
        h('td', null, badge(label, kind)),
        h('td', null, control),
        h('td', null, notes));
      // passwd's system accounts are hidden by default; a sheet row is a person and stays visible.
      const quiet = ['skipped_out_of_range', 'orphan_shadow'].includes(it.classification) && !it.id.startsWith('sheet:');
      row.hidden = !st.showSkipped && quiet;
      row.dataset.skippable = String(quiet);
      rows.push(row);
    }
    const count = (c) => plan.items.filter((i) => i.classification === c).length;
    const skipped = count('skipped_out_of_range') + count('orphan_shadow');
    const hidden = rows.filter((r) => r.dataset.skippable === 'true').length;
    const toggle = h('input', { type: 'checkbox', checked: st.showSkipped });
    toggle.addEventListener('change', () => {
      st.showSkipped = toggle.checked;
      for (const r of rows) if (r.dataset.skippable === 'true') r.hidden = !toggle.checked;
    });
    const bulk = conflictOptions.length ? h('select', { 'aria-label': tr('已存在的 user 全部設成', 'Set all existing users to') },
      h('option', { value: '' }, tr('已存在的全部設成…', 'Set all existing to…')), h('option', { value: 'skip' }, ACTION.skip),
      conflictOptions.map((o) => h('option', { value: o }, ACTION[o] || o))) : null;
    if (bulk) bulk.addEventListener('change', () => {
      for (const it of plan.items) {
        const sel = selects.get(it.id);
        if (sel && it.classification === 'conflict' && it.options.includes(bulk.value)
          && !(it.exclusive_with || []).some((o) => selects.get(o)?.value !== 'skip')) sel.value = bulk.value;
      }
      bulk.value = '';
    });
    const go_ = h('button', { class: 'primary', type: 'button', onclick: () => confirmCommit(selects) }, tr('確認匯入', 'Import…'));
    parts.push(panel(tr('預覽', 'Preview'), {
      flush: true,
      sub: tr(`新的 ${count('new')}、已存在 ${count('conflict')}、不合規則或重複 ${count('invalid') + count('duplicate')}${skipped ? `、略過 ${skipped}` : ''}`,
        `new ${count('new')}, existing ${count('conflict')}, invalid or duplicate ${count('invalid') + count('duplicate')}${skipped ? `, skipped ${skipped}` : ''}`),
      actions: [hidden ? h('label', { class: 'check small' }, toggle, h('span', null, tr('顯示略過的行', 'Show skipped lines'))) : null, bulk, go_],
    }, table([tr('行', 'Line'), tr('名稱', 'Name'), 'uid', tr('姓名', 'Full name'), tr('分類', 'Class'), tr('動作', 'Action'), tr('說明', 'Notes')], rows, tr('沒有可匯入的內容。', 'Nothing to import.'))));
    out.replaceChildren(...parts, mapping);
  };

  const confirmCommit = (selects) => {
    const plan = st.plan;
    const decisions = [...selects].map(([id, sel]) => ({ id, action: sel.value }));
    const chosen = decisions.filter((d) => d.action !== 'skip');
    if (!chosen.length) return toast(tr('沒有勾選任何要匯入的項目', 'Nothing is selected for import'), 'error');
    const byId = new Map(plan.items.map((i) => [i.id, i]));
    const creates = chosen.filter((d) => ['create', 'remap_to_uid'].includes(d.action));
    const updates = chosen.filter((d) => !['create', 'remap_to_uid'].includes(d.action));
    const list = updates.map((d) => {
      const it = byId.get(d.id);
      return h('li', null, mono(it.username), tr(`：${ACTION[d.action]}`, `: ${ACTION[d.action]}`),
        it.diff.length ? h('span', { class: 'muted small' }, tr(`（${it.diff.map((x) => x.field).join('、')}）`, ` (${it.diff.map((x) => x.field).join(', ')})`)) : null);
    });
    formDialog({
      title: tr('確認匯入', 'Confirm import'),
      intro: tr(`將建立 ${creates.length} 筆、覆寫 ${updates.length} 筆。全部在同一個交易裡完成，任何一筆失敗就整批不動。`,
        `Creates ${creates.length} and overwrites ${updates.length}. Everything happens in one transaction: if any one fails, nothing changes.`),
      fields: [], columns: 1, submitText: tr('匯入', 'Import'),
      onSubmit: async () => {
        try {
          const r = await api('POST', `/teams/${t.id}/import/commit`, { input: st.input, plan_digest: plan.plan_digest, decisions });
          showResult(r);
        } catch (e) {
          if (e.status === 409) {
            toast(tr('預覽之後 team 有變動，已重新預覽，請再確認一次', 'The team changed since the preview; previewed again, please confirm once more'), 'error');
            st.plan = null;
            await preview();
            return;
          }
          throw e;
        }
      },
    });
    if (list.length) document.querySelector('dialog .dlg-body form').before(h('ul', { class: 'small' }, list));
  };

  const showResult = (r) => {
    const line = (label, names) => names.length ? h('div', null, h('strong', null, tr(`${label} ${names.length}：`, `${label} ${names.length}: `)), names.join(tr('、', ', '))) : null;
    out.replaceChildren(panel(tr('匯入完成', 'Import done'), { sub: tr('節點下一次同步後生效', 'Takes effect at the next sync of the nodes') },
      line(tr('建立 user', 'Users created'), r.created_users), line(tr('更新 user', 'Users updated'), r.updated_users), line(tr('建立群組', 'Groups created'), r.created_groups),
      line(tr('更新群組', 'Groups updated'), r.updated_groups), line(tr('建立 portal 帳號', 'Portal accounts created'), r.created_accounts),
      h('div', { class: 'row' }, link(`/teams/${t.id}/users`, tr('看 user 清單', 'View users')))));
    toast(tr('匯入完成', 'Import done'));
    teamCache.delete(t.id);
  };

  return h('div', { class: 'stack' },
    panel(tr('批量匯入', 'Bulk import'), { sub: tr('先預覽，勾選後才寫入；已存在的 user 預設略過，不會默默覆寫',
      'Preview first; nothing is written until you choose. Existing users are skipped by default, never silently overwritten') },
      h('nav', { class: 'tabs' }, tabSheet, tabPosix),
      sheetPane, posixPane,
      h('div', { class: 'spread' }, h('label', { class: 'field' }, h('span', null, tr('匯入目標', 'Import target')), target), h('div', { class: 'row' }, editBtn, previewBtn))),
    out);
}

// ---- 註冊審核（DESIGN §2.7） ------------------------------------------------------------

let regShowAll = false;

/** Profile keys the forms do not edit: custom extra columns and admin_extra other than note / expire_at / submitted_at. */
function otherFields(u) {
  const known = new Set(CONTACTS.map(([k]) => k));
  const out = Object.entries(u.extra || {}).filter(([k]) => !known.has(k)).map(([k, v]) => [`extra.${k}`, v]);
  for (const [k, v] of Object.entries(u.admin_extra || {})) {
    if (!['note', 'expire_at', 'submitted_at'].includes(k)) out.push([`admin_extra.${k}`, v]);
  }
  return out.map(([k, v]) => [k, typeof v === 'string' ? v : JSON.stringify(v)]);
}

function contactsOf(extra) {
  return CONTACTS.filter(([k]) => extra?.[k]).map(([k, label]) => tr(`${label}：${extra[k]}`, `${label}: ${extra[k]}`)).join(tr('　', '   '));
}

async function teamRegistrations(t) {
  const list = await api('GET', `/teams/${t.id}/registrations${regShowAll ? '?status=all' : ''}`);
  const toggle = h('input', { type: 'checkbox', checked: regShowAll });
  toggle.addEventListener('change', () => { regShowAll = toggle.checked; refresh(); });
  const cards = list.map((r) => {
    const d = r.detail || {};
    const decide = (body, done) => act(() => api('POST', `/teams/${t.id}/registrations/${r.id}`, body), done);
    const actions = r.status === 'pending' ? [
      h('button', { class: 'small danger', type: 'button', onclick: () => formDialog({
        title: tr(`拒絕 ${r.username} 的申請？`, `Reject the application of ${r.username}?`),
        intro: tr('申請人的 portal 帳號會保留，可以再申請。', 'The applicant\'s portal account is kept and they can apply again.'),
        columns: 1, danger: true, submitText: tr('拒絕', 'Reject'),
        fields: [{ name: 'reason', label: tr('理由（申請人看得到）', 'Reason (the applicant sees it)'), type: 'textarea', rows: 3 }],
        onSubmit: (v) => decide({ action: 'reject', reason: v.reason }, tr('已拒絕', 'Rejected')),
      }) }, tr('拒絕', 'Reject')),
      h('button', { class: 'small primary', type: 'button', onclick: () => formDialog({
        title: tr(`核准 ${r.username}`, `Approve ${r.username}`),
        intro: tr('建立 user 並綁定申請人的 portal 帳號；申請時設的密碼就是節點密碼。', 'Creates the user and links the applicant\'s portal account; the password set when applying is the node password.'),
        fields: [
          { name: 'username', label: 'Username', value: r.username },
          { name: 'uid', label: 'uid', type: 'number', placeholder: tr('同學號／員工編號', 'same as the student / employee ID') },
        ],
        submitText: tr('核准', 'Approve'),
        onSubmit: (v) => decide({ action: 'approve', username: v.username, uid: v.uid ?? undefined }, tr(`已核准 ${v.username}`, `Approved ${v.username}`)),
      }) }, tr('核准', 'Approve')),
    ] : [badge(REG_STATUS[r.status], r.status === 'approved' ? 'ok' : 'danger')];
    return panel(d.full_name || r.username, { sub: tr(`${fmtTime(r.created_at)} 送出 · portal 帳號 ${r.login}`, `Submitted ${fmtTime(r.created_at)} · portal account ${r.login}`), actions },
      h('dl', { class: 'facts' },
        h('dt', null, tr('想要的 username', 'Requested username')), h('dd', null, mono(r.username)),
        h('dt', null, tr('學號', 'Student ID')), h('dd', null, d.student_id || '—'),
        h('dt', null, 'Email'), h('dd', null, d.email || '—'),
        h('dt', null, tr('電話', 'Phone')), h('dd', null, d.phone || '—'),
        h('dt', null, tr('聯絡方式', 'Contacts')), h('dd', null, contactsOf(d.extra) || '—'),
        h('dt', null, tr('備註', 'Note')), h('dd', null, d.note || '—'),
        r.reason ? [h('dt', null, tr('拒絕理由', 'Reason for rejection')), h('dd', null, r.reason)] : null));
  });
  const closed = t.registration_mode === 'closed';
  return h('div', { class: 'stack' },
    closed ? h('div', { class: 'notice warn' }, tr('自助註冊目前關閉：到「設定」把自助註冊改成「需審核」或「開放」，再把註冊連結給申請人。',
      'Self-registration is closed: on the Settings tab set it to "needs approval" or "open", then give applicants the registration link.')) : null,
    h('div', { class: 'spread' },
      h('span', { class: 'muted' }, regShowAll ? tr(`共 ${list.length} 筆`, `${list.length} in all`) : tr(`${list.length} 筆等候審核`, `${list.length} pending`)),
      h('label', { class: 'check small' }, toggle, h('span', null, tr('也顯示已處理的', 'Also show handled ones')))),
    list.length ? h('div', { class: 'grid2' }, cards)
      : h('div', { class: 'empty panel' }, regShowAll ? tr('沒有任何申請。', 'No applications.') : tr('沒有等候審核的申請。', 'No pending applications.')));
}

// ---- 註冊頁（公開） ----------------------------------------------------------------------

async function renderRegister(teamId, mine) {
  const shell = (...kids) => app.replaceChildren(h('div', { class: 'login-wrap' },
    h('div', { class: 'login register' }, h('div', { class: 'brand' }, h('span', { class: 'brand-mark' }, 'P'), 'Account Portal'), ...kids,
      h('div', { class: 'lang-row' }, langSwitch()))));
  let form;
  try {
    form = await api('GET', `/register/${teamId}`);
  } catch (e) {
    if (mine !== seq) return;
    return shell(h('h2', null, tr('沒有開放註冊', 'Registration not open')),
      h('p', { class: 'lead' }, e.status === 404 ? tr('這個 team 目前沒有開放自助註冊。請向管理者確認連結。', 'This team does not accept self-registration right now. Please check the link with an administrator.') : describe(e)),
      h('a', { class: 'button', href: '#/' }, tr('回到 portal', 'Back to the portal')));
  }
  if (mine !== seq) return;
  const already = me && me.users.some((u) => u.team_id === form.team_id);
  if (already) {
    return shell(h('h2', null, tr(`${form.team} 申請`, `Apply to ${form.team}`)), h('p', { class: 'lead' }, tr('你的帳號在這個 team 已經有 user，不需要再申請。', 'Your account already has a user in this team; no need to apply again.')),
      h('a', { class: 'button', href: '#/' }, tr('進入 portal', 'Go to the portal')));
  }
  const fields = [
    { name: 'username', label: tr('想要的 username *', 'Requested username *'), required: true,
      hint: tr('節點上的帳號名稱：小寫英數、- 與 _，以字母開頭', 'Your account name on the nodes: lower-case letters, digits, - and _, starting with a letter'), autocomplete: 'username' },
  ];
  if (!me) {
    fields.push(
      { name: 'password', label: tr('密碼 *', 'Password *'), type: 'password', autocomplete: 'new-password', hint: tr('至少 8 個字元；portal 與節點用同一組', 'At least 8 characters; the portal and the nodes share it') },
      { name: 'password2', label: tr('再輸入一次 *', 'Repeat password *'), type: 'password', autocomplete: 'new-password' });
  }
  fields.push(
    { name: 'full_name', label: tr('姓名 *', 'Full name *'), required: true, autocomplete: 'name' },
    { name: 'student_id', label: tr('學號／員工編號 *', 'Student / employee ID *'), required: true, inputmode: 'numeric',
      hint: tr(`數字，在 ${showRanges(form.uid_ranges)} 之間；核准後就是你在節點上的 uid`, `A number within ${showRanges(form.uid_ranges)}; once approved it is your uid on the nodes`) },
    { name: 'email', label: 'Email *', required: true, autocomplete: 'email' },
    { name: 'phone', label: tr('電話', 'Phone'), autocomplete: 'tel' },
    ...CONTACTS.map(([k, label]) => ({ name: 'c_' + k, label })),
    ...(form.identities || []).map((i) => ({ name: 'i_' + i.key, type: 'checkbox', wide: true,
      label: tr(`申請身分：${i.name_zh}`, `Ask for the identity: ${i.name_en}`), hint: i.description || null })),
    { name: 'note', label: tr('備註（給管理者）', 'Note (for the administrators)'), type: 'textarea', rows: 2, wide: true });
  if (form.code_required) fields.push({ name: 'code', label: tr('邀請碼 *', 'Invitation code *'), required: true, wide: true });
  const outside = form.trusted_network === false;
  const intro = me
    ? tr(`你已登入為 ${me.account.login}，申請會掛在這個帳號下，不用再設密碼。`, `You are signed in as ${me.account.login}; the application goes under this account and needs no new password.`)
    : tr(`送出時會同時建立 portal 帳號（登入名稱就是 username）。${form.mode === 'open' ? '送出後立即開通。' : '送出後由管理者審核。'}`,
      `Submitting also creates a portal account (its login is the username). ${form.mode === 'open' ? 'It is activated right away.' : 'An administrator reviews it.'}`)
      + (outside ? tr('你現在從外部網路連線：之後要從內網登入 portal。', ' You are connecting from outside: sign in to the portal later from the internal network.') : '');
  const f = makeForm({
    fields, submitText: tr('送出申請', 'Submit application'),
    onSubmit: async (v) => {
      if (!me && v.password !== v.password2) throw new Error(tr('兩次輸入的密碼不同', 'The two passwords differ'));
      if (!/^[0-9]+$/.test(v.student_id || '')) throw new Error(tr('學號／員工編號要填數字', 'The student / employee ID must be a number'));
      const contacts = {};
      for (const [k] of CONTACTS) if (v['c_' + k]) contacts[k] = v['c_' + k];
      const body = { username: v.username, full_name: v.full_name, student_id: v.student_id, email: v.email, phone: v.phone, contacts, note: v.note,
        identities: (form.identities || []).filter((i) => v['i_' + i.key]).map((i) => i.key) };
      if (!me) body.password = v.password;
      if (form.code_required) body.code = v.code;
      const r = await api('POST', `/register/${teamId}`, body);
      await loadMe().catch(() => null);
      const approved = r.request.status === 'approved';
      shell(h('h2', null, approved ? tr('已開通', 'Activated') : tr('申請已送出', 'Application submitted')),
        h('p', { class: 'lead' }, approved
          ? tr(`${form.team} 的 user ${r.request.username} 已建立，節點同步後就能用剛才的密碼登入。`,
            `User ${r.request.username} of ${form.team} has been created; once the nodes sync you can sign in with the password you just set.`)
          : tr(`${form.team} 的管理者審核後，user ${r.request.username} 才會建立。${outside ? '請從內網登入 portal 查看進度。' : '可以登入 portal 查看進度。'}`,
            `User ${r.request.username} is created once an administrator of ${form.team} approves. ${outside ? 'Sign in to the portal from the internal network to follow the progress.' : 'You can sign in to the portal to follow the progress.'}`)),
        outside ? null : h('a', { class: 'button primary', href: '#/' }, tr('進入 portal', 'Go to the portal')));
    },
  });
  const switchAccount = me ? h('button', { class: 'small', type: 'button', onclick: async () => {
    await api('POST', '/auth/logout').catch(() => null);
    me = null;
    render();
  } }, tr('不是你？登出後用新帳號申請', 'Not you? Sign out and apply with a new account')) : null;
  shell(h('h2', null, tr(`申請加入 ${form.team}`, `Apply to join ${form.team}`)), h('p', { class: 'lead' }, `${form.org} · ${intro}`), switchAccount, f);
}

// ---- identities (DESIGN §2.11) -----------------------------------------------------------

const identName = (i) => (i ? tr(i.name_zh, i.name_en) : '—');
const identBadge = (i) => (i ? h('span', { class: 'badge accent', title: `id-${i.key}` }, identName(i)) : null);
/** A date field's value → the end of that day here, in Unix seconds; '' → null. */
const endOfDay = (v) => (v ? Math.floor(new Date(`${v}T23:59:59`).getTime() / 1000) : null);
const dayInput = (ts) => {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
};
const expiryField = (ts) => ({ name: 'expires_at', label: tr('到期日（留空表示不到期）', 'Ends on (empty: no end)'), type: 'date', value: dayInput(ts) });

function identityDecisions(id) {
  return [
    h('button', { class: 'small primary', type: 'button', onclick: () => formDialog({
      title: tr('同意這個身分申請', 'Approve this identity request'), submitText: tr('同意', 'Approve'), columns: 1,
      fields: [expiryField(null)],
      onSubmit: (v) => act(() => api('POST', `/identity-requests/${id}/approve`, { expires_at: endOfDay(v.expires_at) }), tr('已同意', 'Approved')),
    }) }, tr('同意', 'Approve')),
    h('button', { class: 'small danger', type: 'button', onclick: () => formDialog({
      title: tr('退回這個身分申請', 'Reject this identity request'), submitText: tr('退回', 'Reject'), danger: true, columns: 1,
      fields: [{ name: 'reason', label: tr('原因（會告訴申請人）', 'Reason (the person is told)'), type: 'textarea', rows: 2, wide: true }],
      onSubmit: (v) => act(() => api('POST', `/identity-requests/${id}/reject`, { reason: v.reason }), tr('已退回', 'Rejected')),
    }) }, tr('退回', 'Reject')),
  ];
}

/** The org's identities: the list for everybody who may see some, the range and new ones for the org admin. */
async function identitiesPanel(orgId) {
  const r = await api('GET', `/orgs/${orgId}/identities`).catch(() => null);
  if (!r || (!r.may_manage && !r.identities.length)) return null;
  const rows = r.identities.map((i) => rowLink(`/identities/${i.id}`,
    h('td', null, link(`/identities/${i.id}`, identName(i)), h('div', { class: 'muted small' }, mono(`id-${i.key}`), ` · gid ${i.gid}`)),
    h('td', null, i.default ? badge(tr('預設：所有組織成員', 'default: every member of the organization'), 'accent')
      : i.public ? badge(tr('公開', 'public'), 'ok') : badge(tr('不公開', 'not public'))),
    h('td', null, i.default ? null : i.member ? badge(i.expires_at ? tr(`你有，到 ${fmtTime(i.expires_at)}`, `yours until ${fmtTime(i.expires_at)}`) : tr('你有', 'yours'), 'accent') : null,
      i.admin && !i.default ? badge(tr('你管理成員', 'you manage members'), 'accent') : null,
      i.requested ? badge(tr('申請中', 'asked for'), 'warn') : null),
    h('td', { class: 'pre-wrap muted' }, i.description || '')));
  const add = r.may_manage ? h('button', { class: 'primary', type: 'button', onclick: () => formDialog({
    title: tr('新增身分', 'Add identity'), submitText: tr('新增', 'Add'),
    intro: tr('身分屬於整個組織。成員是 portal 帳號；資源（GPU 節點、掛載點）屬於某個身分時，只有它的成員拿得到、看得到，team admin 也一樣。gid 從組織的身分範圍配，節點上叫 id-<key>。',
      'An identity belongs to the whole organization. Its members are portal accounts; a resource (a GPU node, a mount point) of an identity is only for its members, team admins included. The gid comes from the organization\'s identity range; on the nodes it is id-<key>.'),
    fields: [
      { name: 'name_zh', label: tr('中文名稱', 'Chinese name'), required: true, placeholder: '博士生' },
      { name: 'name_en', label: tr('英文名稱', 'English name'), required: true, placeholder: 'PhD student' },
      { name: 'key', label: 'key', required: true, placeholder: 'phd', hint: tr('小寫英數、- 與 _，以字母開頭', 'Lower-case letters, digits, - and _, starting with a letter') },
      { name: 'public', label: tr('公開：出現在註冊表單，大家可以申請', 'Public: on the registration form, anybody may ask for it'), type: 'checkbox' },
      { name: 'description', label: tr('說明', 'Description'), type: 'textarea', rows: 2, wide: true },
    ],
    onSubmit: async (v) => {
      const i = await api('POST', `/orgs/${orgId}/identities`, v);
      go(`/identities/${i.id}`);
    },
  }) }, tr('新增身分', 'Add identity')) : null;
  const range = r.may_manage ? makeForm({
    columns: 2,
    fields: [
      { name: 'range', label: tr('身分的 gid 範圍', 'gid range of identities'), value: r.range ? `${r.range[0]}-${r.range[1]}` : '', placeholder: '10000-10999',
        hint: tr('不能和組織內任何 team 的範圍重疊', 'May not overlap a range of any team in the organization') },
      { name: 'default', label: tr('預設身分', 'Default identity'), type: 'select', value: r.default ? String(r.default) : '',
        options: [['', '—'], ...r.identities.map((i) => [String(i.id), identName(i)])],
        hint: tr('所有組織成員都帶著它；主機與掛載點沒有指定身分時就是它', 'Every member of the organization holds it; a machine or mount point given no identity is its') },
    ],
    submitText: tr('儲存', 'Save'),
    onSubmit: (v) => act(async () => {
      const [lo, hi] = parseRanges(v.range)[0] || [];
      await api('PUT', `/orgs/${orgId}/identity-range`, { range: lo ? [lo, hi] : null });
      if (String(r.default || '') !== v.default) await api('PUT', `/orgs/${orgId}/default-identity`, { identity: v.default ? Number(v.default) : null });
    }, tr('已儲存', 'Saved')),
  }) : null;
  return panel(tr('身分', 'Identities'), { flush: !range, actions: add,
    sub: tr('碩士生、博士生、合作者……：資源可以只給某個身分', 'Master\'s students, PhD students, collaborators…: a resource can be for one identity only') },
    range ? h('div', { class: 'stack' }, range, table([tr('身分', 'Identity'), tr('註冊表單', 'Registration form'), '', tr('說明', 'Description')], rows, tr('還沒有身分。', 'No identities yet.')))
      : table([tr('身分', 'Identity'), tr('註冊表單', 'Registration form'), '', tr('說明', 'Description')], rows, tr('還沒有身分。', 'No identities yet.')));
}

async function pageIdentity(id) {
  const i = await api('GET', `/identities/${id}`);
  const manage = i.may_manage;
  const members = i.may_manage_members;
  const out = [pageHead(identName(i), { crumbs: [h('span', null, tr('身分', 'Identities'))],
    sub: [mono(`id-${i.key}`), ` · gid ${i.gid}`], actions: [i.public ? badge(tr('公開', 'public'), 'ok') : badge(tr('不公開', 'not public'))] })];
  if (i.description) out.push(h('p', { class: 'pre-wrap' }, i.description));
  if (i.default) {
    out.push(h('div', { class: 'notice' }, tr('這是組織的預設身分：所有組織成員都帶著它，不必也不能另外加人。主機與掛載點沒有指定身分時就是它。',
      'This is the organization\'s default identity: every member of the organization holds it, and nobody is added to it. A machine or mount point given no identity is its.')));
  } else if (members) {
    const now = Date.now() / 1000;
    const rows = i.members.map((m) => h('tr', null,
      h('td', null, mono(m.login), m.display_name ? h('div', { class: 'muted small' }, m.display_name) : null),
      h('td', null, m.expires_at ? [fmtTime(m.expires_at), m.current ? null : h('div', null, badge(tr('已到期', 'ended'), 'danger'))] : tr('不到期', 'no end'),
        m.current && m.expires_at && m.expires_at - now < 14 * 86400 ? h('div', null, badge(tr('即將到期', 'ending soon'), 'warn')) : null),
      h('td', { class: 'pre-wrap' }, m.note || ''),
      h('td', { class: 'muted small' }, m.added_by || '—', h('div', null, fmtTime(m.added_at))),
      h('td', { class: 'actions' },
        h('button', { class: 'small', type: 'button', onclick: () => formDialog({
          title: tr(`${m.login} 的身分`, `${m.login}'s identity`), columns: 1,
          fields: [expiryField(m.expires_at), { name: 'note', label: tr('備註', 'Note'), value: m.note, wide: true }],
          onSubmit: (v) => act(() => api('PUT', `/identities/${id}/members/${encodeURIComponent(m.login)}`, { expires_at: endOfDay(v.expires_at), note: v.note }), tr('已儲存', 'Saved')),
        }) }, tr('到期日', 'End')),
        h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
          title: tr(`拿掉 ${m.login} 的身分？`, `Take the identity from ${m.login}?`), confirmText: tr('拿掉', 'Remove'),
          message: tr('屬於這個身分的 GPU 與掛載點，他就拿不到了；正在用的容器在寬限時間後重啟。', 'They lose the GPUs and mount points of this identity; containers using them restart after a grace period.'),
          onConfirm: () => act(() => api('DELETE', `/identities/${id}/members/${encodeURIComponent(m.login)}`), tr('已拿掉', 'Removed')),
        }) }, tr('拿掉', 'Remove')))));
    const add = h('button', { class: 'primary', type: 'button', onclick: () => formDialog({
      title: tr('加入成員', 'Add member'), submitText: tr('加入', 'Add'),
      fields: [{ name: 'login', label: tr('portal 帳號的 login', 'portal account login'), required: true }, expiryField(null),
        { name: 'note', label: tr('備註', 'Note'), wide: true, placeholder: tr('例：預計 2027 年 6 月畢業', 'e.g. graduates in June 2027') }],
      onSubmit: (v) => act(() => api('PUT', `/identities/${id}/members/${encodeURIComponent(v.login)}`, { expires_at: endOfDay(v.expires_at), note: v.note }), tr('已加入', 'Added')),
    }) }, tr('加入成員', 'Add member'));
    if (i.requests.length) {
      out.push(panel(tr('等待決定的申請', 'Requests waiting for a decision'), { flush: true },
        table([tr('申請人', 'Asked by'), tr('備註', 'Note'), tr('送出時間', 'Submitted'), ''], i.requests.map((r) => h('tr', null,
          h('td', null, mono(r.login), r.display_name ? h('div', { class: 'muted small' }, r.display_name) : null),
          h('td', { class: 'pre-wrap' }, r.note || '—'), h('td', null, fmtTime(r.created_at)),
          h('td', { class: 'actions' }, ...identityDecisions(r.id)))))));
    }
    out.push(panel(tr('成員', 'Members'), { flush: true, actions: add, sub: tr(`${i.members.filter((m) => m.current).length} 人；到期後自動失效`, `${i.members.filter((m) => m.current).length} people; a membership stops counting when it ends`) },
      table(['Login', tr('到期', 'Ends'), tr('備註', 'Note'), tr('誰加的', 'Added by'), ''], rows, tr('還沒有成員。', 'No members yet.'))));
  }
  if (manage) {
    out.push(h('div', { class: 'grid2' },
      i.default ? null : panel(tr('身分 admin', 'Identity admins'), { sub: tr('可以加入、移除這個身分的成員，審核申請。和 team admin 無關。', 'Add and remove members of this identity and decide requests. Unrelated to team admins.') },
        loginChips(i.admins || [], true, (logins) => api('PUT', `/identities/${id}/admins`, { accounts: logins }))),
      panel(tr('設定', 'Settings'), null, makeForm({
        fields: [
          { name: 'name_zh', label: tr('中文名稱', 'Chinese name'), value: i.name_zh, required: true },
          { name: 'name_en', label: tr('英文名稱', 'English name'), value: i.name_en, required: true },
          { name: 'public', label: tr('公開：出現在註冊表單，大家可以申請', 'Public: on the registration form, anybody may ask for it'), type: 'checkbox', value: i.public, wide: true },
          { name: 'description', label: tr('說明', 'Description'), type: 'textarea', rows: 2, value: i.description, wide: true },
        ],
        onSubmit: (v) => act(() => api('PATCH', `/identities/${id}`, v), tr('已儲存', 'Saved')),
      }), h('div', { class: 'spread' }, h('span', { class: 'muted' }, tr('還有節點、GPU 或掛載點屬於它時不能刪除。', 'It cannot be deleted while nodes, GPUs or mount points belong to it.')),
        h('button', { class: 'danger', type: 'button', onclick: () => confirmAction({
          title: tr(`刪除身分 ${identName(i)}？`, `Delete identity ${identName(i)}?`), confirmText: tr('刪除', 'Delete'), typed: i.key,
          message: tr('成員與申請一起刪除。', 'Its members and requests go with it.'),
          onConfirm: async () => {
            await api('DELETE', `/identities/${id}`);
            toast(tr('已刪除', 'Deleted'));
            go(`/orgs/${i.org_id}`);
          },
        }) }, tr('刪除身分', 'Delete identity'))))));
  }
  return h('div', { class: 'page' }, ...out);
}

/** The account page: one's identities, requests, what one may ask for, what one manages. */
async function myIdentitiesPanel() {
  const m = await api('GET', '/me/identities').catch(() => null);
  if (!m || (!m.held.length && !m.requests.length && !m.open.length && !m.managed.length)) return null;
  const STATUS = { pending: [tr('等待決定', 'waiting'), 'warn'], approved: [tr('已通過', 'approved'), 'ok'], rejected: [tr('未通過', 'not approved'), 'danger'], cancelled: [tr('已撤回', 'withdrawn'), ''] };
  return panel(tr('身分', 'Identities'), { sub: tr('有些 GPU 與資料只給特定身分', 'Some GPUs and data are only for certain identities') },
    h('div', { class: 'stack' },
      h('div', { class: 'chips' }, m.held.length ? m.held.map((i) => h('span', { class: 'chip static', title: i.description || '' }, identName(i),
        i.expires_at ? h('small', { class: 'muted' }, ` · ${tr('到', 'until')} ${fmtTime(i.expires_at)}`) : null))
        : h('span', { class: 'muted' }, tr('（還沒有身分）', '(no identities yet)'))),
      m.requests.length ? table([tr('申請的身分', 'Asked for'), tr('狀態', 'State'), tr('時間', 'When'), ''], m.requests.map((r) => h('tr', null,
        h('td', null, identName(r.identity)),
        h('td', null, badge(STATUS[r.status][0], STATUS[r.status][1]), r.reason ? h('div', { class: 'muted small' }, r.reason) : null),
        h('td', null, fmtTime(r.decided_at || r.created_at)),
        h('td', { class: 'actions' }, r.status === 'pending' ? h('button', { class: 'small', type: 'button',
          onclick: () => act(() => api('DELETE', `/identity-requests/${r.id}`), tr('已撤回', 'Withdrawn')) }, tr('撤回', 'Withdraw')) : null)))) : null,
      m.open.length ? h('div', { class: 'row' }, h('span', { class: 'muted' }, tr('可以申請：', 'You may ask for:')),
        m.open.map((i) => h('button', { class: 'small', type: 'button', title: i.description || '', onclick: () => formDialog({
          title: tr(`申請身分：${i.name_zh}`, `Ask for the identity: ${i.name_en}`), submitText: tr('送出', 'Send'), columns: 1,
          intro: i.description || null,
          fields: [{ name: 'note', label: tr('備註（給審核的人）', 'Note (for whoever decides)'), wide: true }],
          onSubmit: (v) => act(() => api('POST', `/identities/${i.id}/requests`, { note: v.note }), tr('已送出', 'Sent')),
        }) }, identName(i)))) : null,
      m.managed.length ? h('div', { class: 'row' }, h('span', { class: 'muted' }, tr('你管理成員的身分：', 'Identities whose members you manage:')),
        m.managed.map((i) => link(`/identities/${i.id}`, identName(i)))) : null));
}

// ---- servers and GPUs: claims (DESIGN §11) -----------------------------------------------

const GPU_STATE = { pending: [tr('等待審核', 'pending'), 'warn'], scheduled: [tr('已排定', 'scheduled'), 'accent'], active: [tr('進行中', 'active'), 'ok'],
  ended: [tr('已結束', 'ended'), ''], rejected: [tr('未通過', 'rejected'), 'danger'], withdrawn: [tr('已撤回', 'withdrawn'), ''], released: [tr('提前結束', 'ended early'), ''] };
/** Who holds a plan: a group (a project, a person's own group, or team-everyone, marked
 *  `everyone`), or a project the viewer may not see. */
const holderName = (hd) => !hd || hd.kind === 'hidden' ? tr('其他專案', 'another project')
  : hd.personal ? tr(`個人：${hd.label}`, `personal: ${hd.label}`) : hd.label;
const holderHref = (hd) => (hd && hd.kind === 'group' ? `#/groups/${hd.id}` : null);
const sameHolder = (a, b) => a.kind === b.kind && (a.kind !== 'group' || a.id === b.id);
/** No GPUs on a server is for logging in only. */
const gpuWhat = (gpus) => gpus.length ? `GPU ${gpus.map((g) => g.index ?? g).join(', ')}` : tr('只登入', 'log in only');
/** A plan's servers, each with its GPUs (DESIGN §11.2). */
const planParts = (r) => r.servers.map((s) => ({ server: s, gpus: r.gpus.filter((g) => g.node === s.id) }));
const planWhere = (r) => planParts(r).map((p) => `${p.server.hostname} · ${gpuWhat(p.gpus)}`).join(tr('；', '; '));
/** A plan may have no end (DESIGN §11.2): `end_at` is null. */
const gpuWhen = (r) => r.end_at == null ? tr(`${fmtTime(r.start_at)} 起，不設結束`, `from ${fmtTime(r.start_at)}, no end`) : `${fmtTime(r.start_at)} – ${fmtTime(r.end_at)}`;
/** Unix seconds ↔ the value of a datetime-local input, in local time. */
const localInput = (ts) => {
  const d = new Date(ts * 1000);
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`;
};
const fromLocal = (v) => Math.floor(new Date(v).getTime() / 1000);
const FAR = 253402300799;
const gpuNames = (list) => list.map((g) => `${g.hostname} GPU ${g.index}`).join(', ');

// The request rules' items (DESIGN §11.2): what each counts, as the settings and the plan dialog
// say it. A reject item holds over its limit, an accept item within it; `{n}` is the limit.
const RULE_ITEM = {
  days: { reject: tr('天數超過 {n} 天', 'Longer than {n} days'), accept: tr('天數不超過 {n} 天', 'At most {n} days'),
    hint: tr('從現在算起；不設結束的兩邊都不算', 'Counted from now; one with no end is neither'), n: { reject: 28, accept: 2 } },
  personal: { reject: tr('申請給個人（user group）', 'For somebody\'s own group (user group)') },
  unshared_conflicts: { reject: tr('和別人不可共用的計畫重疊', 'Overlaps a plan of others that does not share'),
    hint: tr('同時段、同一張 GPU，對方的計畫沒有勾「可共用」', 'The same GPU at the same time, in a plan not ticked shareable') },
  gpus: { reject: tr('GPU 超過 {n} 張', 'More than {n} GPUs'), accept: tr('GPU 不超過 {n} 張', 'At most {n} GPUs'), n: { reject: 4, accept: 2 } },
  requester_gpus: { reject: tr('申請人名下 GPU 超過 {n} 張', 'The requester would have more than {n} GPUs'),
    accept: tr('申請人名下 GPU 不超過 {n} 張', 'The requester would have at most {n} GPUs'),
    hint: tr('這次的加上申請人同一段時間其他已核准的計畫，同一張只算一次；計畫算在當初申請的人名下', 'This one and the requester\'s other approved plans at that time, each GPU once; a plan counts for whoever asked for it'),
    n: { reject: 4, accept: 2 } },
  conflicts: { accept: tr('不和別人已核准的計畫重疊', 'Overlaps no approved plan of others'), hint: tr('同時段、同一張 GPU', 'The same GPU at the same time') },
  review_gpus: { accept: tr('不含需審核的 GPU', 'No GPU that requires review'), hint: tr('GPU 的標籤，在伺服器的「身分與標籤」設定', 'A GPU\'s tag, set in the server\'s identities and tags') },
};
/** Items that are ticked or not, with no limit. */
const RULE_FLAGS = new Set(['personal', 'unshared_conflicts', 'conflicts', 'review_gpus']);

/** How what is asked for stands against an item: why it is turned down, or why it waits. */
function ruleHit(x) {
  const v = x.value == null ? null : Math.round(x.value * 10) / 10;
  switch (x.measure) {
    case 'days': return v == null ? tr('不設結束', 'no end') : tr(`${v} 天（上限 ${x.limit}）`, `${v} days (limit ${x.limit})`);
    case 'gpus': return tr(`${v} 張 GPU（上限 ${x.limit}）`, `${v} GPUs (limit ${x.limit})`);
    case 'requester_gpus': return tr(`申請人名下會有 ${v} 張 GPU（上限 ${x.limit}）`, `the requester would have ${v} GPUs (limit ${x.limit})`);
    case 'conflicts': return tr(`和 ${v} 個別人已核准的計畫重疊`, `overlaps ${v} approved ${v === 1 ? 'plan' : 'plans'} of others`);
    case 'unshared_conflicts': return tr(`和 ${v} 個不可共用的計畫重疊`, `overlaps ${v} ${v === 1 ? 'plan' : 'plans'} that do not share`);
    case 'review_gpus': return tr(`含 ${v} 張需審核的 GPU`, `${v} ${v === 1 ? 'GPU requires' : 'GPUs require'} review`);
    case 'personal': return tr('申請給個人', 'for somebody\'s own group');
    default: return x.measure;
  }
}

// Tags (DESIGN §11.2): the server lists them with each team's nodes; these are their names for
// pages that show tags without having fetched the list.
let TAG_DEFS = [];
const TAG_FALLBACK = { shareable: tr('可共用', 'shareable'), 'require-review': tr('需審核', 'review required') };
const tagLabel = (on, name) => {
  const d = TAG_DEFS.find((x) => x.on === on && x.name === name);
  return d ? d.label[LANG] || d.label.en : TAG_FALLBACK[name] || name;
};
const tagAbout = (d) => d.about[LANG] || d.about.en;

/** Other holders on the same GPUs at the same time: told, not refused; whoever approves decides. */
function overlapNote(list) {
  if (!list || !list.length) return null;
  return h('div', { class: 'overlaps' }, list.map((o) => h('div', null,
    tr(`和 ${holderName(o.holder)} 重疊：${gpuNames(o.gpus)} · ${gpuWhen(o)}${o.people == null ? '' : ` · ${o.people} 人`}`,
      `overlaps ${holderName(o.holder)}: ${gpuNames(o.gpus)} · ${gpuWhen(o)}${o.people == null ? '' : ` · ${o.people} ${o.people === 1 ? 'person' : 'people'}`}`),
    o.state === 'pending' ? tr('（也在等審核）', ' (also pending)') : null,
    o.shareable === false && o.state !== 'pending' ? tr('（不可共用）', ' (does not share)') : null)));
}

/** Approving or rejecting a plan, or a change of one. */
function gpuDecisions(id) {
  return [
    h('button', { class: 'small primary', type: 'button', onclick: () => act(() => api('POST', `/plans/${id}/approve`, {}), tr('已同意', 'Approved')) }, tr('同意', 'Approve')),
    h('button', { class: 'small danger', type: 'button', onclick: () => formDialog({
      title: tr('退回', 'Reject'), submitText: tr('退回', 'Reject'), danger: true, columns: 1,
      fields: [{ name: 'reason', label: tr('原因（會告訴申請人）', 'Reason (whoever asked is told)'), type: 'textarea', rows: 2, wide: true }],
      onSubmit: (v) => act(() => api('POST', `/plans/${id}/reject`, { reason: v.reason }), tr('已退回', 'Rejected')),
    }) }, tr('退回', 'Reject')),
  ];
}

/** The rows of a list of plans, with what each viewer may do: the holder's managers edit, end and
 *  withdraw; whoever approves does too, and decides. A change that waits shows under its plan. */
function planRows(list, { t, manager, approver, showHolder }) {
  return list.map((r) => {
    const live = r.state === 'active' || r.state === 'scheduled';
    const group = r.holder.kind === 'group' ? { id: r.holder.id, label: r.holder.label } : null;
    const may = !!group && (manager || approver);
    const c = r.change;
    const withdraw = (id, what) => h('button', { class: 'small', type: 'button', onclick: () => act(() => api('POST', `/plans/${id}/withdraw`, {}), tr('已撤回', 'Withdrawn')) }, what);
    return h('tr', null,
      showHolder ? h('td', null, holderHref(r.holder) ? h('a', { href: holderHref(r.holder) }, holderName(r.holder)) : holderName(r.holder)) : null,
      h('td', { class: 'pre-wrap' }, r.purpose || h('span', { class: 'faint' }, tr(`計畫 #${r.id}`, `Plan #${r.id}`)),
        (r.tags || []).map((x) => [' ', badge(tagLabel('plan', x))]),
        h('div', { class: 'muted small' }, r.requested_by ? tr(`申請人 ${r.requested_by}`, `asked by ${r.requested_by}`) : '')),
      h('td', null, planWhere(r), overlapNote(r.overlaps),
        c ? h('div', { class: 'plan-change' }, badge(tr('變更等待審核', 'change pending'), 'warn'),
          h('div', null, planWhere(c), ' · ', gpuWhen(c)), c.purpose !== r.purpose ? h('div', { class: 'muted small' }, c.purpose) : null,
          overlapNote(c.overlaps),
          h('div', { class: 'muted small' }, tr(`${c.requested_by || ''} 提出；審核前照原本的計畫`, `asked by ${c.requested_by || '—'}; the plan goes on as it is until then`)),
          h('div', { class: 'row' }, approver ? gpuDecisions(c.id) : null, may ? withdraw(c.id, tr('撤回變更', 'Withdraw the change')) : null)) : null),
      h('td', null, gpuWhen(r)),
      h('td', null, badge(GPU_STATE[r.state][0], GPU_STATE[r.state][1]), r.reason ? h('div', { class: 'muted small' }, r.reason) : null),
      h('td', { class: 'actions' },
        may && (live || r.state === 'pending') ? h('button', { class: 'small', type: 'button', onclick: () => planDialog({ group, t, plan: r }) }, tr('編輯', 'Edit')) : null,
        may && r.state === 'pending' ? withdraw(r.id, tr('撤回', 'Withdraw')) : null,
        approver && r.state === 'pending' ? gpuDecisions(r.id) : null,
        may && live ? h('button', { class: 'small danger', type: 'button', onclick: () => confirmAction({
          title: tr('結束這個計畫？', 'End this plan?'), confirmText: tr('結束', 'End'),
          message: r.state === 'scheduled' ? tr('還沒開始，取消後不會生效。', 'It has not started; it is called off.')
            : tr(`${holderName(r.holder)} 從現在起不再有 ${planWhere(r)}；正在用的容器在 5 分鐘後重啟，只靠這個計畫登入的人會被鎖住。`,
              `${holderName(r.holder)} stops having ${planWhere(r)} now; containers using it restart after 5 minutes, and whoever logged in by this plan alone is locked out.`),
          onConfirm: () => act(() => api('POST', `/plans/${r.id}/end`, {}), tr('已結束', 'Ended')),
        }) }, tr('結束', 'End')) : null));
  });
}

/** Per GPU a row, the plans of the window as bars, stacked where they overlap: approved solid,
 *  pending dashed, team-everyone light. */
function gpuTimeline(node, sched, teamId) {
  const span = sched.to - sched.from;
  const pct = (ts) => `${Math.max(0, Math.min(100, ((ts - sched.from) / span) * 100))}%`;
  const days = [];
  const first = new Date(sched.from * 1000);
  first.setHours(0, 0, 0, 0);
  for (let d = new Date(first); d.getTime() / 1000 < sched.to; d.setDate(d.getDate() + 1)) {
    const ts = d.getTime() / 1000;
    if (ts >= sched.from) days.push(h('span', { class: 'tl-tick', vars: { '--l': pct(ts) } }, `${d.getMonth() + 1}/${d.getDate()}`));
  }
  const row = (label, plans) => {
    const lanes = [];
    const bars = plans.map((r) => {
      const from = Math.max(r.start_at, sched.from);
      const to = r.end_at == null ? sched.to : Math.min(r.end_at, sched.to);
      let lane = lanes.findIndex((end) => end <= from);
      if (lane < 0) { lane = lanes.length; lanes.push(to); } else lanes[lane] = to;
      const name = holderName(r.holder);
      return h('a', { class: 'tl-bar' + (r.state === 'pending' ? ' pending' : '') + (r.holder.everyone ? ' everyone' : ''), href: holderHref(r.holder, teamId),
        vars: { '--l': pct(from), '--w': `${Math.max(0.8, ((to - from) / span) * 100)}%`, '--lane': lane },
        title: `${name} · ${gpuWhen(r)}${r.state === 'pending' ? ' · ' + tr('等待審核', 'pending') : ''}` }, name);
    });
    return h('div', { class: 'tl-row' }, h('div', { class: 'tl-label' }, label), h('div', { class: 'tl-track', vars: { '--lanes': Math.max(1, lanes.length) } }, ...bars));
  };
  const rows = node.gpus.filter((g) => g.present).map((g) => row(`GPU ${g.index}`, sched.plans.filter((r) => r.gpus.some((x) => x.id === g.id))));
  if (!rows.length) return null;
  return h('div', { class: 'timeline' },
    h('div', { class: 'tl-row tl-head' }, h('div', { class: 'tl-label' }), h('div', { class: 'tl-track' }, ...days)),
    ...rows);
}

function identityOptions(list, mine) {
  // The org admin gives any identity; a team admin only the ones they hold. No identity is
  // the org's default one (DESIGN §2.11), so it comes first and stands for ''.
  const dflt = list.find((i) => i.default);
  const usable = list.filter((i) => !i.default && (mine || i.member));
  return [['', dflt ? identName(dflt) : '—'], ...usable.map((i) => [String(i.id), identName(i)])];
}

/**
 * The request rules (DESIGN §11.2): items team admins tick, each with its limit. Anything over a
 * ticked reject item is turned down on the spot; else what is within every ticked accept item is
 * approved on its own; else it waits. Whoever approves is not held to them.
 */
function gpuRulesPanel(t, r) {
  const boxes = [];
  const list = (kind) => r.rule_items[kind].map((m) => {
    const it = RULE_ITEM[m] || {};
    const set = r.rules[kind][m];
    const box = h('input', { type: 'checkbox', checked: set != null });
    const num = RULE_FLAGS.has(m) ? null : h('input', { type: 'number', class: 'rule-n', min: 0, max: 3650, step: 1,
      value: set ?? (it.n ? it.n[kind] : 1), 'aria-label': tr('上限', 'Limit'),
      oninput: () => { box.checked = true; } });
    boxes.push({ kind, m, box, num });
    const [before, after] = (it[kind] || m).split('{n}');
    return h('label', { class: 'check rule-item' }, box,
      h('span', null, before, num, after ?? '', it.hint ? h('small', null, it.hint) : null));
  });
  const save = h('button', { class: 'primary', type: 'button', onclick: () => act(async () => {
    const body = { reject: {}, accept: {} };
    for (const x of boxes) {
      if (!x.box.checked) continue;
      const n = x.num ? Number(x.num.value) : 0;
      if (!Number.isInteger(n) || n < 0) throw new Error(tr('上限要是 0 以上的整數', 'A limit is a whole number, 0 or more'));
      body[x.kind][x.m] = n;
    }
    await api('PUT', `/teams/${t.id}/gpu-settings`, body);
  }, tr('已儲存', 'Saved')) }, tr('儲存', 'Save'));
  return panel(tr('申請規則', 'Request rules'), {
    sub: tr('送出計畫時照這些條件判斷：符合任一項拒絕條件就直接拒絕；否則符合全部的核准條件就自動核准；其他的等審核。審核的人新增或修改計畫不受這些條件限制。',
      'Each plan sent is held against these: over any ticked reject item, it is turned down on the spot; else within every ticked accept item, it is approved on its own; else it waits. Whoever approves is not held to them.'),
    actions: save },
  h('div', { class: 'grid2 rules' },
    h('fieldset', { class: 'rule-list' }, h('legend', null, tr('拒絕條件（任一項成立就拒絕）', 'Turn down when any holds')), ...list('reject')),
    h('fieldset', { class: 'rule-list' }, h('legend', null, tr('自動核准條件（全部成立才核准）', 'Approve on its own when all hold')), ...list('accept'),
      h('p', { class: 'muted small' }, tr('一項都不勾：每個都要審核。', 'None ticked: every plan waits for somebody.')))));
}

async function teamGpus(t, admin) {
  const [r, idents] = await Promise.all([
    api('GET', `/teams/${t.id}/nodes`),
    api('GET', `/orgs/${t.org_id}/identities`).catch(() => ({ identities: [], may_manage: false })),
  ]);
  TAG_DEFS = r.tags || [];
  const out = [];
  if (admin) out.push(gpuRulesPanel(t, r));
  if (!r.nodes.length) {
    out.push(h('p', { class: 'muted' }, tr('還沒有伺服器回報。伺服器用新版 agent 同步後會自動出現，一開始大家共用。', 'No server has reported yet. Servers show up once they sync with the new agent, shared by everybody at first.')));
  }
  const scheds = await Promise.all(r.nodes.map((n) => api('GET', `/nodes/${n.id}/schedule`).catch(() => ({ plans: [], now: {}, you: null, from: 0, to: 1 }))));
  const ctx = { t, defaultIdentity: r.default_identity, idents: idents.identities, orgAdminHere: orgAdmin(t.org_id), approver: can(t, 'gpus.approve'),
    gpuTags: TAG_DEFS.filter((d) => d.on === 'gpu') };
  r.nodes.forEach((n, i) => out.push(serverPanel(n, scheds[i], ctx)));
  return h('div', { class: 'stack' },
    h('p', { class: 'muted' }, tr('每張卡片是一張 GPU。點下去看現在誰在用、接下來誰要用，也可以替專案或自己申請。標著「你拿得到」的，你的容器現在就看得到。',
      'Each card is a GPU. Click it to see who uses it now and who will next, and to ask for it for a project or yourself. Those marked "yours now" show up in your containers already.')),
    ...out);
}

/** A server: whether the viewer logs in, its GPUs as cards (two a row), and behind a fold the
 *  next 14 days and every plan, where whoever approves changes, ends or decides them. */
function serverPanel(n, sched, { t, defaultIdentity, idents, orgAdminHere, approver, gpuTags = [] }) {
  const now = Date.now() / 1000;
  const holdingNow = sched.plans.filter((x) => x.state === 'active' && x.start_at <= now);
  const you = sched.you;
  const own = n.identity && (!defaultIdentity || n.identity.id !== defaultIdentity.id) ? n.identity : null;
  const models = new Map();
  for (const g of n.gpus.filter((x) => x.present)) models.set(g.model || 'GPU', (models.get(g.model || 'GPU') || 0) + 1);
  // The server's identity, and each GPU's identity and tags, in one dialog.
  const gpuOptions = [['', tr('跟著伺服器', 'follow the server')], ...idents.filter((i) => orgAdminHere || i.member).map((i) => [String(i.id), identName(i)])];
  const editable = n.gpus.filter((g) => g.may_edit);
  const tagKey = (g, d) => `t${g.id}_${d.name}`;
  const edit = n.may_edit || editable.length ? h('button', { class: 'small', type: 'button', onclick: () => formDialog({
    title: tr(`${n.hostname} 的身分與標籤`, `Identities and tags on ${n.hostname}`), columns: 1,
    intro: [tr('身分：計畫之外再加一道，只有這個身分的成員能登入、拿到 GPU，其他人看不到；帳號照樣同步但被鎖住。',
      'Identity: on top of the plans, only members of the identity log in and get the GPUs, and nobody else sees them; the others\' accounts are there but locked.'),
    ...gpuTags.map((d) => [' ', tr(`「${tagLabel('gpu', d.name)}」：`, `"${tagLabel('gpu', d.name)}": `), tagAbout(d)])],
    fields: [
      n.may_edit ? { name: 'node', label: tr('伺服器', 'Server'), type: 'select', value: n.identity ? String(n.identity.id) : '', options: identityOptions(idents, orgAdminHere), wide: true } : null,
      ...editable.flatMap((g) => [
        { name: `g${g.id}`, label: `GPU ${g.index}`, type: 'select', value: g.own_identity && g.identity ? String(g.identity.id) : '', options: gpuOptions, wide: true },
        ...gpuTags.map((d) => ({ name: tagKey(g, d), label: tr(`GPU ${g.index}：${tagLabel('gpu', d.name)}`, `GPU ${g.index}: ${tagLabel('gpu', d.name)}`), type: 'checkbox',
          value: (g.tags || []).includes(d.name), wide: true })),
      ]),
    ].filter(Boolean),
    onSubmit: (v) => act(async () => {
      const id = (x) => (x ? Number(x) : null);
      if (n.may_edit && id(v.node) !== (n.identity ? n.identity.id : null)) await api('PATCH', `/nodes/${n.id}`, { identity: id(v.node) });
      for (const g of editable) {
        const patch = {};
        if (id(v[`g${g.id}`]) !== (g.own_identity && g.identity ? g.identity.id : null)) patch.identity = id(v[`g${g.id}`]);
        const had = (g.tags || []).filter((x) => !gpuTags.some((d) => d.name === x));
        const tags = [...had, ...gpuTags.filter((d) => v[tagKey(g, d)]).map((d) => d.name)].sort();
        if (tags.join() !== [...(g.tags || [])].sort().join()) patch.tags = tags;
        if (Object.keys(patch).length) await api('PATCH', `/gpus/${g.id}`, patch);
      }
    }, tr('已儲存', 'Saved')),
  }) }, gpuTags.length ? tr('身分與標籤', 'Identities and tags') : tr('身分', 'Identity')) : null;

  const card = (g) => {
    const on = holdingNow.filter((x) => x.gpus.some((y) => y.id === g.id));
    const projects = on.filter((x) => !x.holder.everyone);
    const shared = on.some((x) => x.holder.everyone);
    const next = sched.plans.filter((x) => !x.holder.everyone && x.start_at > now && x.gpus.some((y) => y.id === g.id))
      .sort((a, b) => a.start_at - b.start_at)[0];
    const mine = you && you.gpus.includes(g.uuid);
    const state = !g.present ? 'absent' : projects.length ? 'held' : shared ? 'shared' : 'free';
    const who = !g.present ? badge(tr('不在', 'absent'), 'danger')
      : projects.length ? projects.map((x, i) => [i ? '、' : null,
        holderHref(x.holder, t.id) ? h('a', { href: holderHref(x.holder, t.id) }, holderName(x.holder)) : holderName(x.holder),
        h('span', { class: 'muted small' }, x.end_at == null ? tr('（不設結束）', ' (no end)') : tr(`（到 ${fmtTime(x.end_at)}）`, ` (until ${fmtTime(x.end_at)})`))])
        : shared ? tr('共用：大家都能用', 'Shared: everybody\'s') : h('span', { class: 'muted' }, tr('沒有人佔用', 'Nobody holds it'));
    const open = g.present ? () => gpuDialog(n, g, sched, t) : null;
    return h('div', { class: 'gpu-card ' + state, role: open ? 'button' : null, tabindex: open ? 0 : null,
      title: open ? tr('看誰在用、申請這張 GPU', 'Who uses it; ask for it') : null,
      onclick: open ? (ev) => { if (!ev.target.closest('a, button')) open(); } : null,
      onkeydown: open ? (ev) => { if (ev.key === 'Enter' && ev.target === ev.currentTarget) open(); } : null },
    h('div', { class: 'gpu-top' }, h('strong', null, `GPU ${g.index}`),
      h('span', { class: 'muted small' }, [models.size > 1 ? g.model : null, g.memory_mb ? `${Math.round(g.memory_mb / 1024)} GB` : null].filter(Boolean).join(' · '))),
    h('div', { class: 'gpu-who' }, who),
    h('div', { class: 'gpu-foot' },
      mine ? badge(tr('你拿得到', 'yours now'), 'ok') : null,
      g.own_identity ? identBadge(g.identity) : null,
      (g.tags || []).map((x) => badge(tagLabel('gpu', x), 'warn')),
      next ? h('span', { class: 'muted small' }, tr(`${fmtTime(next.start_at)} 起 ${holderName(next.holder)}`, `${holderName(next.holder)} from ${fmtTime(next.start_at)}`),
        next.state === 'pending' ? tr('（等待審核）', ' (pending)') : null) : null));
  };

  const plans = sched.plans.filter((x) => x.state === 'active' || x.state === 'scheduled' || x.state === 'pending');
  return panel(n.hostname, { actions: edit,
    sub: [own ? [identBadge(own), ' '] : null,
      you ? [you.login ? badge(tr('你可以登入', 'you may log in'), 'ok') : badge(tr('你不能登入', 'you may not log in')), ' '] : null,
      [...models].map(([m, c]) => `${c} × ${m}`).join('、') || tr('沒有 GPU', 'no GPUs'),
      h('span', { class: 'faint' }, tr(` · 最後回報 ${fmtTime(n.seen_at)}`, ` · last report ${fmtTime(n.seen_at)}`))] },
    n.gpus.length ? h('div', { class: 'gpu-grid' }, n.gpus.map(card))
      : h('p', { class: 'muted' }, tr('這台沒有 GPU；誰能登入跟著有它的計畫，共用時大家都能。', 'No GPUs here; whoever has it in a plan logs in, everybody when it is shared.')),
    plans.length ? h('details', { class: 'more' }, h('summary', null, tr('未來 14 天與所有計畫', 'The next 14 days and every plan')),
      gpuTimeline(n, sched, t.id),
      table([tr('誰', 'Who'), tr('計畫', 'Plan'), tr('伺服器與 GPU', 'Servers and GPUs'), tr('時段', 'Time'), tr('狀態', 'State'), ''],
        planRows(plans, { t, manager: false, approver, showHolder: true }))) : null);
}

/** One GPU: who has it now and who will next, and asking for it for a group the viewer may ask
 *  for (their own, a project they own or are admin of; whoever approves: any, team-everyone too). */
async function gpuDialog(n, g, sched, t) {
  const now = Date.now() / 1000;
  const approver = can(t, 'gpus.approve');
  const on = sched.plans.filter((x) => x.gpus.some((y) => y.id === g.id));
  const current = on.filter((x) => x.state === 'active' && x.start_at <= now);
  const next = on.filter((x) => !current.includes(x)).sort((a, b) => a.start_at - b.start_at);
  const groups = await api('GET', `/teams/${t.id}/groups${approver ? '' : '?mine=1'}`).catch(() => []);
  const live = groups.filter((x) => !GROUP_STATUS[x.status]);
  const asks = live.filter((x) => approver || plansFor(t, x.id))
    .sort((a, b) => (b.kind === 'user' && me.owner_of.includes(b.id)) - (a.kind === 'user' && me.owner_of.includes(a.id))
      || (a.kind === 'everyone') - (b.kind === 'everyone') || groupLabel(a).localeCompare(groupLabel(b)));
  const onlyMember = live.filter((x) => x.kind === 'normal' && !asks.includes(x) && me.member_of.includes(x.id));
  const nameOf = (x) => (x.kind === 'user' && me.owner_of.includes(x.id) ? tr(`我自己（${x.name}）`, `Myself (${x.name})`)
    : x.kind === 'user' ? tr(`${x.name}（個人）`, `${x.name} (personal)`) : x.kind === 'everyone' ? tr('team-everyone（大家共用）', 'team-everyone (everybody)') : groupLabel(x));
  const who = (x) => [holderHref(x.holder) ? h('a', { href: holderHref(x.holder) }, holderName(x.holder)) : holderName(x.holder),
    h('span', { class: 'muted small' }, ' · ', gpuWhen(x), x.purpose ? ` · ${x.purpose}` : '')];
  const sel = asks.length ? h('select', { 'aria-label': tr('給誰', 'For whom') }, asks.map((x) => h('option', { value: x.id }, nameOf(x)))) : null;
  let dlg;
  dlg = openDialog(`${n.hostname} · GPU ${g.index}`,
    h('p', { class: 'muted' }, [g.model, g.memory_mb ? `${Math.round(g.memory_mb / 1024)} GB` : null, g.identity ? identName(g.identity) : null].filter(Boolean).join(' · '),
      (g.tags || []).map((x) => [' ', badge(tagLabel('gpu', x), 'warn')])),
    h('h3', null, tr('現在使用中', 'In use now')),
    current.length ? h('ul', { class: 'plain' }, current.map((x) => h('li', null, ...who(x)))) : h('p', { class: 'muted' }, tr('沒有人佔用。', 'Nobody holds it.')),
    next.length ? [h('h3', null, tr('接下來', 'Next')), h('ul', { class: 'plain' }, next.map((x) => h('li', null, ...who(x),
      x.state === 'pending' ? [' ', badge(tr('等待審核', 'pending'), 'warn')] : null)))] : null,
    h('h3', null, tr('申請使用', 'Ask for it')),
    sel ? h('div', { class: 'row' }, sel, h('button', { class: 'primary', type: 'button', onclick: () => {
      const group = asks.find((x) => String(x.id) === sel.value);
      dlg.close();
      planDialog({ group, t, pre: { servers: [n.id], gpus: [g.id] } });
    } }, approver ? tr('分配', 'Allocate') : tr('申請', 'Ask')))
      : h('p', { class: 'muted' }, tr('你沒有可以申請的專案。', 'There is no project you may ask for.')),
    onlyMember.length ? h('p', { class: 'muted small' }, tr(`你只是成員的專案（${onlyMember.map(groupLabel).join('、')}）請 owner 或 admin 申請，或請他們讓你可以申請計畫。`,
      `Projects you are only a member of (${onlyMember.map(groupLabel).join(', ')}): their owner or an admin asks, or lets you ask for plans.`)) : null,
    h('p', { class: 'muted small' }, tr('申請會建立一個新的計畫，已選好這台伺服器與這張 GPU；也可以到專案頁編輯現有的計畫。',
      'Asking makes a new plan with this server and GPU picked; a plan the project has can be edited on its page instead.')));
}

/** A project's or a person's plans: all of them in force now together are what it has (DESIGN
 *  §11.2). Its managers and whoever approves add, edit and end them. */
async function groupPlansPanel(g, t, manager) {
  const list = await api('GET', `/groups/${g.id}/plans`).catch(() => null);
  if (!list) return null;
  const approver = can(t, 'gpus.approve');
  const add = manager || approver ? h('button', { class: 'primary', type: 'button', onclick: () => planDialog({ group: g, t }) }, tr('新增計畫', 'New plan')) : null;
  if (!list.length && !add) return null;
  const open = list.filter((r) => ['active', 'scheduled', 'pending'].includes(r.state));
  const past = list.filter((r) => !open.includes(r));
  const total = new Map();
  for (const r of list.filter((x) => x.state === 'active')) {
    for (const p of planParts(r)) {
      const e = total.get(p.server.id) || { server: p.server, gpus: new Map() };
      for (const x of p.gpus) e.gpus.set(x.id, x);
      total.set(p.server.id, e);
    }
  }
  const sum = [...total.values()].sort((a, b) => a.server.hostname.localeCompare(b.server.hostname));
  const head = [tr('計畫', 'Plan'), tr('伺服器與 GPU', 'Servers and GPUs'), tr('時段', 'Time'), tr('狀態', 'State'), ''];
  const opts = { t, manager, approver, showHolder: false };
  return panel(tr('伺服器與 GPU', 'Servers and GPUs'), { flush: true, actions: add,
    sub: g.kind === 'user' ? tr(`${g.name} 個人的計畫：登入與 GPU 只給這個人`, `${g.name}'s own plans: logging in and GPUs for this person alone`)
      : g.kind === 'everyone' ? tr('大家共用的計畫：進行中時 team 裡符合身分的每個人都能登入、拿得到 GPU', 'What everybody shares: while a plan is active, everybody of the team whose identities fit logs in and gets its GPUs')
      : tr('專案的計畫：進行中時專案裡符合身分的成員都能登入、拿得到 GPU', 'The project\'s plans: while one is active, every member whose identities fit logs in and gets its GPUs') },
    h('div', { class: 'plan-total' }, h('strong', null, tr('現在有', 'Has now')),
      sum.length ? sum.map((e) => h('span', { class: 'chip static' }, `${e.server.hostname} · ${gpuWhat([...e.gpus.values()].sort((a, b) => a.index - b.index))}`))
        : h('span', { class: 'muted' }, tr('沒有進行中的計畫', 'No plan is active')),
      h('span', { class: 'muted small' }, tr('（所有進行中的計畫合起來）', '(all active plans together)'))),
    table(head, planRows(open, opts), tr('沒有進行中或等待審核的計畫。', 'No plan is active or waiting.')),
    past.length ? h('details', { class: 'more' }, h('summary', null, tr(`已結束的計畫（${past.length}）`, `Past plans (${past.length})`)),
      table(head, planRows(past, opts))) : null);
}

/**
 * A new plan of `group`, or `plan` edited: what for, when, which servers with which of their
 * GPUs, and its tags; ticking a GPU ticks its server, unticking a server unticks its GPUs (DESIGN
 * §11.2). As it is filled in it shows who else holds each GPU then (red: a plan that does not
 * share, orange: one that does), what it would overlap, and what sending it would do: in force,
 * approved on its own, waiting, or turned down, with why. What would be turned down is not sent.
 */
async function planDialog({ group, t, plan = null, pre = {} }) {
  const r = await api('GET', `/teams/${t.id}/nodes`);
  TAG_DEFS = r.tags || [];
  const nodes = r.nodes;
  if (!nodes.length) return toast(tr('沒有你看得到的伺服器', 'There is no server you may see'), 'error');
  const approver = can(t, 'gpus.approve');
  // Now, to the minute the form shows; the server takes a start up to 10 minutes back as now.
  const now = Math.floor(Date.now() / 1000 / 60) * 60;
  const started = !!plan && plan.state === 'active';
  const servers = new Set(plan ? plan.servers.map((s) => s.id) : pre.servers || []);
  const gpus = new Set(plan ? plan.gpus.map((x) => x.id) : pre.gpus || []);
  for (const n of nodes) for (const x of n.gpus) if (gpus.has(x.id)) servers.add(n.id);
  const name = group.label || groupLabel(group);
  const me_ = { kind: 'group', id: group.id };
  const preview = h('div', { class: 'overlaps' });
  const verdict = h('div', { class: 'plan-verdict', 'aria-live': 'polite' });
  const scheds = new Map();
  // The plan's tags this person may tick; the others it has stay as they are.
  const planTags = TAG_DEFS.filter((d) => d.on === 'plan' && (d.set_by === 'holder' || approver));
  const keptTags = plan ? (plan.tags || []).filter((x) => !planTags.some((d) => d.name === x)) : [];
  let form;
  const fields = [
    { name: 'purpose', label: tr('計畫名稱／用途', 'What the plan is for'), value: plan ? plan.purpose : '', wide: true, placeholder: tr('例：ASR 模型訓練', 'e.g. training an ASR model') },
    { name: 'start', label: tr('開始', 'Start'), type: 'datetime-local', value: localInput(plan ? plan.start_at : now), required: true, readonly: started,
      hint: started ? tr('已經開始，開始時間不能改', 'It has started; its start stays') : null },
    { name: 'end', label: tr('結束', 'End'), type: 'datetime-local', value: plan ? (plan.end_at == null ? '' : localInput(plan.end_at)) : localInput(now + 2 * 86400),
      hint: tr('留空 = 不設結束', 'Empty: no end') },
    ...planTags.map((d) => ({ name: `tag_${d.name}`, label: tagLabel('plan', d.name), type: 'checkbox', wide: true,
      value: plan ? (plan.tags || []).includes(d.name) : false, hint: tagAbout(d) })),
  ];
  const window_ = () => {
    const v = form ? readForm(form, fields) : { start: fields[1].value, end: fields[2].value };
    return [v.start ? fromLocal(v.start) : now, v.end ? fromLocal(v.end) : FAR];
  };
  // Every server one may see; ticked = logging in. A ticked server unfolds its GPUs, and may be
  // folded again; none of them ticked is logging in only.
  const rows = nodes.map((n) => {
    const box = h('input', { type: 'checkbox', name: 'server', value: n.id, checked: servers.has(n.id) });
    const present = n.gpus.filter((x) => x.present);
    const boxes = present.map((x) => h('input', { type: 'checkbox', name: 'gpu', value: x.id, checked: gpus.has(x.id) }));
    const holders = present.map(() => h('span', { class: 'muted' }));
    const labels = present.map((x, i) => h('label', { class: 'check' }, boxes[i],
      h('span', null, `GPU ${x.index}`, (x.tags || []).map((y) => [' ', badge(tagLabel('gpu', y), 'warn')]),
        h('small', null, [x.model, x.identity ? identName(x.identity) : null].filter(Boolean).join(' · '), h('br'), holders[i]))));
    const list = present.length ? h('div', { class: 'plan-gpus', hidden: !boxes.some((b) => b.checked) }, labels) : null;
    const summary = h('span', { class: 'muted small' });
    const toggle = list ? h('button', { class: 'small', type: 'button', onclick: () => { list.hidden = !list.hidden; draw(); } }) : null;
    const draw = () => {
      const picked = present.filter((_, i) => boxes[i].checked);
      summary.textContent = !box.checked ? '' : picked.length ? ` · ${gpuWhat(picked)}` : tr(' · 只登入', ' · log in only');
      if (toggle) {
        toggle.hidden = !box.checked;
        toggle.textContent = list.hidden ? tr(`選 GPU（${present.length} 張）▸`, `Pick GPUs (${present.length}) ▸`) : tr('收合 ▾', 'Fold ▾');
        toggle.setAttribute('aria-expanded', String(!list.hidden));
      }
    };
    box.addEventListener('change', () => {
      if (!box.checked) for (const b of boxes) b.checked = false;
      if (list) list.hidden = !box.checked;
      draw();
      showOverlaps();
    });
    for (const b of boxes) b.addEventListener('change', () => { if (b.checked) box.checked = true; draw(); showOverlaps(); });
    draw();
    return { n, present, holders, labels, el: h('div', { class: 'plan-server' },
      h('div', { class: 'plan-server-head' },
        h('label', { class: 'check' }, box, h('span', null, h('strong', null, n.hostname), summary, n.identity ? [' ', identBadge(n.identity)] : null,
          h('small', null, present.length ? tr(`${present.length} 張 GPU；勾選 = 能登入，展開後可以再勾 GPU`, `${present.length} GPUs; ticked = logging in, unfold to pick GPUs too`)
            : tr('沒有 GPU：勾選 = 能登入', 'No GPUs: ticked = logging in')))),
        toggle),
      list) };
  });
  // Another holder's approved plans on a GPU in the window, this plan and its holder's left out.
  const others = (gpuId, from, until) => {
    const out = new Map();
    for (const s of scheds.values()) {
      for (const x of s.plans) {
        if (sameHolder(x.holder, me_) || (plan && x.id === plan.id)) continue;
        if (!(x.start_at < until && from < (x.end_at ?? FAR)) || !x.gpus.some((y) => y.id === gpuId)) continue;
        out.set(x.id, x);
      }
    }
    return [...out.values()];
  };
  const showOverlaps = () => {
    const [from, until] = window_();
    // Each GPU as it stands then: red held by a plan that does not share, orange by one that does.
    for (const row of rows) {
      row.present.forEach((x, i) => {
        const held = others(x.id, from, until).filter((p) => p.state === 'active' || p.state === 'scheduled');
        const hard = held.filter((p) => !(p.tags || []).includes('shareable'));
        row.labels[i].classList.toggle('taken-hard', hard.length > 0);
        row.labels[i].classList.toggle('taken-soft', !hard.length && held.length > 0);
        const who = [...new Set(held.map((p) => holderName(p.holder)))];
        const own = [...scheds.values()].some((s) => s.plans.some((p) => sameHolder(p.holder, me_) && (!plan || p.id !== plan.id)
          && (p.state === 'active' || p.state === 'scheduled') && p.start_at < until && from < (p.end_at ?? FAR) && p.gpus.some((y) => y.id === x.id)));
        row.holders[i].textContent = !who.length ? (own ? tr(`這段時間：${name} 已經有了`, `then: ${name} has it already`) : tr('這段時間沒有人佔用', 'nobody holds it then'))
          : hard.length ? tr(`這段時間：${who.join('、')}（不可共用）`, `then: ${who.join(', ')} (does not share)`)
            : tr(`這段時間：${who.join('、')}（可共用）`, `then: ${who.join(', ')} (shares)`);
      });
    }
    const picked = new Set(form ? [...form.querySelectorAll('input[name=gpu]:checked')].map((x) => Number(x.value)) : gpus);
    const hits = new Map();
    for (const id of picked) {
      for (const x of others(id, from, until)) {
        const e = hits.get(x.id) || { holder: x.holder, gpus: [], start_at: x.start_at, end_at: x.end_at, state: x.state, people: null,
          shareable: (x.tags || []).includes('shareable') };
        e.gpus.push(...x.gpus.filter((y) => y.id === id));
        hits.set(x.id, e);
      }
    }
    preview.replaceChildren(...(hits.size ? [
      h('div', null, approver ? tr('會和這些計畫重疊（照樣可以分配，大家一起用）：', 'Overlaps these plans (you may still allocate; they share):')
        : tr('會和這些計畫重疊：', 'Overlaps these plans:')),
      overlapNote([...hits.values()]),
    ] : []));
    check();
  };
  // What would be sent, from the form as it is.
  const bodyOf = (v, f) => {
    const servers_ = [...f.querySelectorAll('input[name=server]:checked')].map((x) => Number(x.value));
    const gpus_ = [...f.querySelectorAll('input[name=gpu]:checked')].map((x) => Number(x.value));
    if (!servers_.length) throw new Error(tr('至少勾一台伺服器', 'Tick at least one server'));
    const body = { servers: servers_, gpus: gpus_, end_at: v.end ? fromLocal(v.end) : null, purpose: v.purpose,
      tags: [...keptTags, ...planTags.filter((d) => v[`tag_${d.name}`]).map((d) => d.name)] };
    if (!plan || !started) body.start_at = fromLocal(v.start);
    return body;
  };
  // What sending it would do, asked of the server as the form changes (DESIGN §11.2).
  let seq = 0;
  let timer = null;
  const submit = () => form.querySelector('button[type=submit]');
  const show = (res, err) => {
    const why = (items) => items.map(ruleHit).join(tr('；', '; '));
    const line = (kind, text, more) => [badge(text, kind), more ? h('span', null, ' ', more) : null];
    let out;
    if (err) out = h('span', { class: 'muted' }, describe(err));
    else if (res.outcome === 'reject') out = line('danger', tr('會被拒絕', 'Would be turned down'), tr(`依 team 的規則：${why(res.items)}。改一下時間或 GPU 再送出。`, `by the team's rules: ${why(res.items)}. Change the time or the GPUs.`));
    else if (res.outcome === 'accept') out = line('ok', plan && plan.state !== 'pending' ? tr('變更會自動核准', 'The change is approved on its own') : tr('會自動核准', 'Approved on its own'));
    else if (res.outcome === 'review') {
      out = line('warn', plan && plan.state !== 'pending' ? tr('變更要等審核', 'The change waits for approval') : tr('要等審核', 'Waits for approval'),
        res.items.length ? tr(`沒有自動核准：${why(res.items)}。`, `not approved on its own: ${why(res.items)}.`) : tr('team 沒有設定自動核准。', 'The team approves nothing on its own.'));
    } else if (res.outcome === 'in_force') out = line('ok', tr('存檔就生效', 'In force once saved'));
    else out = h('span', { class: 'muted' }, tr('沒有變更', 'No changes'));
    verdict.replaceChildren(h('strong', null, tr('送出後：', 'Once sent: ')), h('span', null, out));
    const b = submit();
    if (b) b.disabled = !err && res.outcome === 'reject';
  };
  const check = () => {
    if (!form) return;
    clearTimeout(timer);
    timer = setTimeout(async () => {
      const mine = ++seq;
      let res = null;
      let err = null;
      try {
        res = await api('POST', plan ? `/plans/${plan.id}/check` : `/groups/${group.id}/plans/check`, bodyOf(readForm(form, fields), form));
      } catch (e) { err = e; }
      if (mine === seq) show(res, err);
    }, 250);
  };
  const load = async () => {
    const [from, until] = window_();
    await Promise.all(rows.map(async (row) => {
      const s = await api('GET', `/nodes/${row.n.id}/schedule?from=${from}&to=${Math.min(until, from + 400 * 86400)}`).catch(() => null);
      if (s) scheds.set(row.n.id, s);
    }));
    showOverlaps();
  };
  const intro = approver ? tr('你有審核權限：存檔就生效，不受申請規則限制。', 'You approve: it is in force once saved, whatever the request rules say.')
    : plan && plan.state !== 'pending' ? tr('提早結束、拿掉伺服器或 GPU 會立即生效；加伺服器或 GPU、延後結束、提早開始照 team 的申請規則判斷，要審核的話審核前照原本的計畫。',
      'Ending earlier or taking servers or GPUs away is in force at once; more servers or GPUs, a later end or an earlier start go by the team\'s request rules, and the plan goes on as it is until a change is approved.')
      : tr('填的時候下方會即時顯示送出後的結果：自動核准、要等審核，或依 team 的規則被拒絕。', 'As you fill it in, the bottom shows what sending it would do: approved on its own, waiting for approval, or turned down by the team\'s rules.');
  const legend = h('div', { class: 'muted small plan-legend' },
    h('span', { class: 'swatch hard' }), tr('這段時間被別人不可共用的計畫佔用', 'held then by a plan of others that does not share'), ' ',
    h('span', { class: 'swatch soft' }), tr('被別人可共用的計畫佔用', 'by one that shares'));
  let dlg;
  form = makeForm({
    fields, submitText: plan ? tr('儲存', 'Save') : approver ? tr('分配', 'Allocate') : tr('送出申請', 'Send'),
    extra: h('div', { class: 'stack' }, h('div', { class: 'field wide' }, h('span', null, tr('伺服器（勾選 = 能登入）與 GPU', 'Servers (ticked = logging in) and GPUs')), ...rows.map((x) => x.el), legend),
      preview, verdict),
    cancel: h('button', { type: 'button', onclick: () => dlg.close() }, tr('取消', 'Cancel')),
    onSubmit: async (v, f) => {
      const body = bodyOf(v, f);
      if (plan) {
        const res = await api('PATCH', `/plans/${plan.id}`, body);
        dlg.close();
        toast(res.change ? tr('變更已送出，等待審核；在那之前照原本的計畫', 'The change waits for approval; the plan goes on as it is until then') : tr('已更新', 'Updated'));
      } else {
        const res = await api('POST', `/groups/${group.id}/plans`, body);
        dlg.close();
        toast(approver ? tr('已生效', 'In force') : res.status === 'approved' ? tr('已自動核准', 'Approved on its own') : tr('已送出，等待審核', 'Sent; waiting for approval'));
      }
      await refresh();
    },
  });
  for (const k of ['start', 'end']) {
    const input = form.querySelector(`[name=${k}]`);
    if (input) input.addEventListener('change', load);
  }
  form.addEventListener('input', check);
  form.addEventListener('change', check);
  dlg = openDialog(plan ? tr(`編輯 ${name} 的計畫`, `Edit a plan of ${name}`) : approver ? tr(`分配給 ${name}`, `Allocate to ${name}`) : tr(`${name} 新增計畫`, `A new plan for ${name}`),
    h('p', { class: 'muted' }, intro), form);
  await load();
}

// ---- machines: docker / sudo per machine (DESIGN §2.8) -----------------------------------

/** A list of usernames edited as chips; `save(list)` replaces the whole list. */
function nameChips(list, editable, save, dl) {
  const chips = h('div', { class: 'chips' }, list.length ? list.map((name) => h('span', { class: 'chip' + (editable ? '' : ' static') }, name,
    editable ? h('button', { type: 'button', title: tr('移除', 'Remove'), onclick: () => act(() => save(list.filter((x) => x !== name)), tr(`已移除 ${name}`, `Removed ${name}`)) }, '×') : null))
    : h('span', { class: 'muted' }, tr('（沒有人）', '(nobody)')));
  return h('div', { class: 'stack' }, chips, editable ? inlineAdd({ placeholder: 'username', list: dl, label: tr('加入 user', 'Add user'),
    onAdd: (name) => act(() => save([...list, name]), tr(`已加入 ${name}`, `Added ${name}`)) }) : null);
}

async function teamServers(t) {
  const [s, users] = await Promise.all([api('GET', `/teams/${t.id}/servers`), api('GET', `/teams/${t.id}/users`)]);
  const dl = 'dl-server-users';
  const byName = new Map(users.map((u) => [u.username, u]));
  // The default is each user's own attribute: adding or removing one changes that user.
  const saveDefault = (key, before) => async (after) => {
    const changed = [...new Set([...before, ...after])].filter((n) => before.includes(n) !== after.includes(n));
    for (const name of changed) {
      const u = byName.get(name);
      if (!u) throw new Error(tr(`沒有 user ${name}`, `No user ${name}`));
      const groups = new Set(u.host_groups || []);
      if (after.includes(name)) groups.add(key); else groups.delete(key);
      await api('PUT', `/teams/${t.id}/users/${u.id}/host-groups`, { host_groups: [...groups] });
    }
  };
  const pair = (docker, sudo, editable, saveDocker, saveSudo) => h('div', { class: 'grid2' },
    h('div', null, h('h3', null, 'docker'), nameChips(docker, editable, saveDocker, dl)),
    h('div', null, h('h3', null, 'sudo'), nameChips(sudo, editable, saveSudo, dl)));
  const out = [
    h('datalist', { id: dl }, users.map((u) => h('option', { value: u.username }, u.full_name || ''))),
    h('div', { class: 'notice warn' }, tr('docker 與 sudo 都等同那台機器的 root。節點也可以在 agent 設定裡拒收。',
      'docker and sudo both amount to root on the machine. A node can also refuse them in its agent settings.')),
    panel(tr('預設', 'Default'), { sub: tr('沒有自己設定的機器都照這裡，包括還沒向 portal 回報過的機器。這是每個人自己的 docker / sudo 屬性（user 頁也能改）。',
      'Every machine without a list of its own goes by this, machines that never reported to the portal included. It is each user\'s own docker / sudo attribute (also on the user page).') },
      pair(s.default.docker, s.default.sudo, true, saveDefault('docker', s.default.docker), saveDefault('sudo', s.default.sudo))),
  ];
  for (const n of s.servers) {
    const toggle = h('button', { class: 'small', type: 'button', onclick: () => n.own_host_groups
      ? confirmAction({
        title: tr(`${n.hostname} 改回照預設？`, `Make ${n.hostname} go by the default?`), confirmText: tr('改回預設', 'Use the default'),
        message: tr('這台自己的清單會刪除，之後照預設；agent 下一次同步時套用。', 'Its own list is dropped and it goes by the default from now on; the agent applies it at its next sync.'),
        onConfirm: () => act(() => api('PUT', `/nodes/${n.id}/host-groups`, { own: false }), tr('已改回預設', 'Back to the default')),
      })
      : act(() => api('PUT', `/nodes/${n.id}/host-groups`, { own: true }), tr('已改成自己設定，先複製了預設', 'It has a list of its own now, starting as a copy of the default')) },
    n.own_host_groups ? tr('改回照預設', 'Use the default') : tr('這台自己設定', 'Give it its own'));
    out.push(panel(n.hostname, { actions: toggle,
      sub: [n.own_host_groups ? badge(tr('自己設定', 'own list'), 'accent') : badge(tr('照預設', 'default')), ' ',
        n.identity ? [identBadge(n.identity), tr(' 只有這個身分的人能登入 · ', ' only this identity logs in · ')] : identBadge(s.default_identity), ' ',
        n.gpus ? tr(`${n.gpus} 張 GPU · `, `${n.gpus} GPUs · `) : '', tr(`最後回報 ${fmtTime(n.seen_at)}`, `last report ${fmtTime(n.seen_at)}`)] },
      pair(n.docker, n.sudo, n.own_host_groups,
        (list) => api('PUT', `/nodes/${n.id}/host-groups/docker`, { users: list }),
        (list) => api('PUT', `/nodes/${n.id}/host-groups/sudo`, { users: list }))));
  }
  if (!s.servers.length) out.push(h('p', { class: 'muted' }, tr('還沒有機器向 portal 回報。節點用新版 agent 同步後會自動出現。', 'No machine has reported to the portal yet. Nodes show up once they sync with the new agent.')));
  return h('div', { class: 'stack' }, ...out);
}

/** On the user page: the machines with their own docker / sudo, and what this user has there. */
async function ownMachinesOf(t, u) {
  if (!can(t, 'users.host_groups')) return null;
  const s = await api('GET', `/teams/${t.id}/servers`).catch(() => null);
  const own = s ? s.servers.filter((n) => n.own_host_groups) : [];
  if (!own.length) return null;
  return h('div', { class: 'muted small' }, tr('自己設定的機器：', 'Machines with their own list: '),
    own.map((n, i) => {
      const has = ['docker', 'sudo'].filter((k) => n[k].includes(u.username));
      return [i ? '、' : null, link(`/teams/${t.id}/servers`, n.hostname), ` (${has.length ? has.join(', ') : tr('無', 'none')})`];
    }));
}

render();
