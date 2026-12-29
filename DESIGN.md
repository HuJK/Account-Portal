# Account Portal 架構設計書

多機器中心化帳號系統：中央 portal 管理 org / team / group / user，
Linux 客戶端定期拉取所屬 team 的快照，合併生成本機 `passwd` / `shadow` / `group` / `authorized_keys`。

English version: [`DESIGN.en.md`](DESIGN.en.md)

---

## 1. 目標與範圍

- **Server**：單一 binary，提供 Management API（portal 網頁 + 管理操作）與 Sync API（機器拉取帳號資料）。
- **Client**（linux agent）：單一 static binary + systemd timer，拉快照、範圍內合併寫回本機檔案。
- **NAS daemon**（`portal-nasd`，v0.4）：跑在 NAS 上，同步帳號群組、建立存放區目錄、修正權限（§10）。
- **資料庫**：SQLite 單檔（詳見 §7），單一寫入者、低寫入量、讀取為 N 台機器輪詢，完全符合 SQLite 甜蜜點。

非目標（v1 不做）：NSS/PAM 即時查詢、跨 team 帳號共享、sudoers 檔管理（docker / sudo 只管本機群組成員，§2.8）、HA 多寫。

---

## 2. 核心概念與資料模型

### 2.1 兩層帳號：Account 與 User

這是整個設計最重要的拆分。原始需求裡「user」其實混了兩個概念：

| 概念 | 是什麼 | 唯一性 |
|---|---|---|
| **Account** | portal 登入身分（人）。承載角色：system admin / org admin / team admin | 全域唯一 login |
| **User** | team 內的 POSIX 帳號資源：username / uid / gid / crypt hash / ssh keys | team 內唯一 username、uid |

理由：
- org admin、system admin 不隸屬任何 team，沒有 uid，無法塞進 posix user 表。
- 從 passwd 批量匯入的 user 沒有 email、沒登入過 portal，必須能獨立存在。
- 同一個人可以在多個 team 各有一個 posix user（`users.account_id` 可連結，nullable）。

User 的密碼即機器登入密碼（存 crypt(3) 相容 hash，直接進 shadow）。有連結 Account 的 user，
portal 自助服務（改密碼/ssh key/基本資料）透過 Account 登入操作；未連結者由 team admin 代管，
之後可由 team admin 綁定 Account「認領」。

密碼演算法（v0.2 起）：Account 與 User 的密碼都存 crypt(3) 格式，系統生成一律 yescrypt（§8）；
批量匯入可選只建 User，或同時建 Account 並綁定（§5）。

**停用帳號（v0.39）**：system admin 在「portal 帳號」頁停用一個人，portal 與節點一起停，什麼都不刪。
- **portal**：密碼和 passkey 都登入不了。密碼或 passkey 對了，才告訴對方「帳號已停用」（409）；錯了照樣是 401。現在的登入全部登出，還沒過期的 session 也失效。
- **節點**：連結這個帳號的每個 user 在節點上都算鎖定（快照的 `locked`），所以 GPU、NAS 掛載跟著拿掉（§2.11、§11）。帳號停用狀態一改，它的 user 所在的每個 team 的 serial 就加一，節點約一秒內同步。
- **重新啟用**：每個 user 回到自己的「鎖定」設定。停用期間各 user 的 `locked` 不動，所以原本就個別鎖定的 user 仍然鎖定。user 的 API 另外帶 `account_disabled`，畫面標「帳號已停用」。
- **限制**：不能停用自己，也不能停用最後一個還在用的 system admin。停用中的 system admin 不算在「至少留一個」裡，刪除或取消它不受這條限制。命令列的 `portal-server admin <login>` 會順便重新啟用那個帳號，作為 system admin 回來的路。
- **稽核**：`account.disable`、`account.enable`（附它連結的 user）。

### 2.2 實體與階層

```
Org ──< Team ──< User ──(1:1)── UserGroup（特殊 group）
              └─< Group（normal）──< members / admins（皆為同 team 的 User）
Resource（org_id / team_id / group_id，皆 nullable；kind='storage' 為資源池，§10）
Storage ──< Volume ──< Volume ──< …       一棵樹；每個 Volume 歸屬同 team 的一個 Group
Org ──< Identity（身分，§2.11）──< members / admins（皆為 Account）
Team ──(1:1)── team-everyone（特殊 group）：建 team 時一起建立，team 裡每個 user 都在裡面（v0.32）
Team ──< Node ──< GPU（§11）；計畫（§11.2）屬於一個 group：專案群組、個人的 user group 或 team-everyone
```

### 2.3 Team ranges

- `team_ranges(team_id, kind: 'uid'|'gid', lo, hi)`，一個 team 可有多段（v1 UI 可先限制各一段）。
- **同 team 內所有 range（不分 kind）兩兩不相交**。因為 user group 的 gid == uid，
  uid range 事實上同時是「user gid 空間」，uid/gid range 重疊必然撞號。
- 下限強制 `lo >= 1000`（保護系統帳號；可設全域常數）。
- 縮小 range 時若有現存 uid/gid 落到範圍外 → 拒絕（先清理再縮）。
- 不同 team 之間 range **允許重疊**：team 是獨立命名空間，一台機器只訂閱一個 team。

### 2.4 不變量（invariants）總表

全部由 DB constraint + trigger 強制（§7），app 層是第一道、DB 是保底：

1. `UNIQUE(team_id, uid)`、`UNIQUE(team_id, username)` on users；
   `UNIQUE(team_id, gid)`、`UNIQUE(team_id, name)` on groups（user group 也存在 groups 表，
   所以「user group gid vs normal group gid」「username vs group name」的碰撞天然被同一組 unique index 擋掉）。
2. `user.uid` ∈ team 的 uid ranges；normal group 的 `gid` ∈ gid ranges。
3. `user.gid` == 自己的 uid（預設，即 user private group）**或** 同 team 某個 normal group 的 gid。
   不允許指到別人的 user group。
4. **User group**：user 建立時自動建立（`name=username, gid=uid, kind='user', owner=該 user`）；
   username/uid 變更自動連動 group name/gid（user.gid 原本等於舊 uid 的也連動）；
   user 存在期間不可刪除、不可改 gid/owner；user 刪除時自動刪除。
   成員就是那個 user 自己：不能加 members 或 admins（v0.32 起；以前允許加 members）。要和別人共用就建專案群組。
5. group members / admins / owner 必須是**同 team** 的 user。
6. normal group 的 owner nullable；owner user 被刪 → `SET NULL`，由 team admin 重新指派
   （與 resource 的懸空語意一致）。
7. 刪除 normal group 時，若有 user 以它為 primary gid → 拒絕；`force` 模式則把那些 user 的
   gid 重設為各自的 uid 後再刪。
8. Resource 範圍鏈：`group_id` 非空 ⇒ `team_id` = 該 group 的 team；`team_id` 非空 ⇒
   `org_id` = 該 team 的 org。父層被刪 → 對應欄位 `SET NULL`（不能跨即由此保證）。
9. 身分（v0.27，§2.11）：gid 在 org 的身分範圍內；org 的身分範圍與 org 內所有 team 的 range 不重疊；
   `id-` 開頭的名稱保留給身分，不能當 username 或 group name。
10. **team-everyone**（v0.31 改成群組，v0.32 改成特殊 group）：和 user group 一樣是特殊 group。
    建 team 時一起建立：名稱 `team-everyone`、gid 取 gid 範圍內最小的空號（沒有 gid 範圍不能建 team），
    記在 `teams.everyone_group_id`，之後不能改指定、不能取消。team 裡所有 user 都是成員，之後建立的 user 自動加入，
    user 還在 team 裡就不能移出（刪 user、刪 team 照常 CASCADE）。owner 固定是 root（team 裡沒有人是 owner）、
    沒有 admin，所以由 team admin 管理。不能刪除、不能改名；gid 可以像一般 group 一樣改（例如匯入時撞號）。
    DB 裡它是 `kind='normal'`、由 `teams.everyone_group_id` 標出；程式裡是 `GroupKind::Everyone`，API 的 `kind` 是 `everyone`。
    v0.32 以前建立的 team 由 DB 手動指定。

    **特殊 group 的規則**（user group 與 team-everyone）：成員、admin、owner 相關的功能都鎖住；
    資源相關的（存放區、伺服器與 GPU 的計畫、容量上限、可見度、說明）和一般 group 相同，權限檢查只有一套。
    語意上，只給一個人的資源綁他的 user group，給 team 裡所有人的綁 team-everyone。
11. **子群組**（v0.42，§2.12）：子群組與它的上層群組都是同一個 team 的專案群組；每個群組最多一個上層；
    不能在自己底下，隔幾層都一樣。有子群組的群組不能刪除。

### 2.5 刪除語意

| 操作 | 行為 |
|---|---|
| 刪 org | 有 team 時拒絕（RESTRICT）；resource.org_id → NULL |
| 刪 team | CASCADE 刪 users/groups/ranges/machine tokens；resource.team_id → NULL（group_id 隨 group 刪除一併 NULL）。UI 要求輸入 team 名確認 |
| 刪 user | CASCADE 刪 user group、ssh keys、group memberships；group.owner → NULL；Account 不動。user group 名下還有未封存的存放區時拒絕（§10.6）；**NAS 上還有這個 uid 或 user group gid 的檔案時也拒絕**（v0.26）：uid 刪掉後會再分配給新使用者，新使用者會接手那些檔案，家目錄也一樣。uid 看有統計使用者的掛載點，gid 看有統計 user group 的掛載點，規則同下一列；但 uid 的檔案不論在哪都算，封存的存放區裡的也算，因為還原時擁有者不會改。資料要先搬走或改給別人才能刪；只是不讓他登入的話用鎖定。整批刪除時一個人被拒絕整批就停下，錯誤訊息帶上他的名字 |
| 刪 group | 見不變量 7；memberships CASCADE；resource.group_id → NULL。名下還有未封存的存放區時拒絕（§10.6）；**NAS 上還有這個 gid 的檔案時也拒絕**（v0.26）：gid 刪掉後會再分配給新專案（取範圍內最小的空號），新專案會接手那些檔案。依據是掛載點最近一次回報的群組用量（§10.11，約每 5 分鐘一次），只看有統計專案群組的掛載點；封存的存放區在垃圾桶裡、誰都進不去，量到的大小（`trash_bytes`）從用量中扣掉，還沒量好的那個掛載點這次不檢查。錯誤訊息列出每個掛載點的用量與多久前讀的。還有未結束的已核准計畫（伺服器、GPU）時也拒絕（v0.27，§11.2）。user group 與 team-everyone 不能刪（不變量 4、10），team-everyone 隨 team 刪除 |
| 刪身分 | 還有資源（節點、GPU、掛載點）屬於它時拒絕；成員、身分 admin、身分申請 CASCADE（v0.27，§2.11） |
| 刪 account | posix users 的 account_id → SET NULL（posix 帳號不消失，回到未認領狀態） |

### 2.6 User 欄位

```
username, uid, gid, crypt_hash, locked(bool),
home (nullable → 用 team.home_pattern 如 /home/{username}),
shell (nullable → team.default_shell),
password_changed_at (→ shadow lastchg),
-- user editable（白名單）：
full_name, student_id, email, phone,
extra(JSON：聯絡方式 line_id、line_display_name、facebook_id、telegram_id、whatsapp_id …)
-- admin 專用（team admin 以上才能讀寫）：
admin_extra(JSON：note、submitted_at（表單填寫時間）、vpn …), host_groups(docker / sudo，§2.8)
```

> extra 的五個聯絡欄位是固定名稱（`portal-types::profile::CONTACT_KEYS`），網頁、註冊表單與試算表匯入都用同一組；
> 其他 key 也能存，只是網頁不會逐欄顯示。這組欄位來自實驗室原本人工維護的 Google 表單。
>
> 原需求沒提 home/shell，但客戶端生成 passwd 必須有。設計為 team 級預設 + per-user 覆寫，
> 匯入 passwd 時保留原值（等於預設值時存 NULL）。

**學號／員工編號**（v0.12）：實驗室一直拿它當 uid，所以規則跟著 uid 走——
必填、只能是數字、要在 team 的 uid 範圍內、不能是同 team 其他 user 的學號，也不能是別人已用掉的 uid／gid。
自助註冊、管理者新增 user、修改這個欄位時檢查；沒有改到它就不檢查（匯入留下的空值不擋其他欄位存檔）。
註冊時也不能和還在等候審核的申請重複。核准與管理者新增時，**uid 預設就是學號**，可以另外指定。
自動配 uid 時跳過別人當學號的數字。批量匯入不檢查（舊名冊有字母與範圍外的值，見 §5.4）。

**檔案注入防護**：所有會寫進 passwd/group 的欄位嚴格驗證字元集——
username/group name 符合 `^[a-z_][a-z0-9_-]{0,31}$`；GECOS（由 full_name 生成）剝除 `:`、換行與控制字元。
這不是格式潔癖：GECOS 裡一個換行就能在下游 passwd 偽造任意帳號行。

### 2.7 自助註冊（team 可選開放）

`teams.registration_mode`：`closed`（預設）/ `approval` / `open`；
可另設 `registration_code`（邀請碼，非 NULL 時申請必填）。

流程（approval 模式）：

1. 申請人開 team 的註冊頁 `/register/{team}`（closed 時 404）。未登入者填 login、
   密碼（即時以 yescrypt 雜湊，不存明文）、期望 username、基本資料，建立 Account；
   已有 Account 者登入後直接掛申請。
2. 產生 `registration_requests` 一筆 pending；同一 account 對同一 team 僅一筆 pending
   （partial unique index 強制）。此時**尚無 User、不佔 uid**。
3. team admin 在佇列審核：可改 username、指定或自動配 uid → 核准。
   核准 = 呼叫與手動建 user 完全相同的 service（含 bind account），
   並把 Account 的 yescrypt hash 複製為 User 的初始 crypt_hash——
   申請時設的密碼直接可登機器。拒絕：記理由；Account 保留（可再申請其他 team）。
4. `open` 模式：第 2 步直接自動核准（自動配號），仍走同一條 service 路徑。

防濫用：註冊端點 rate limit（每個來源位址 5 分鐘內 10 次）、`registration_code`、
每個 team 的 pending 上限（v1 固定 200 筆）。

實作細節（v0.11）：

- 註冊頁是 `/#/register/{team}`，team 設定頁會顯示這個連結與邀請碼。表單欄位與原本的 Google 表單相同：
  username、密碼、姓名、學號、電話、Email、Line ID、Line 顯示名稱、Facebook ID、Telegram ID、WhatsApp ID、備註。
  必填的是 username、密碼、姓名、學號／員工編號（v0.12，規則見 §2.6）、Email。
- 未登入者申請時，新 Account 的 **login 就是 username**，不另外填；同名的 Account 已存在就請他先登入再申請。
  送出後直接以新帳號登入，總覽頁看得到申請的狀態與拒絕理由。
  從信任的網路以外送出（v0.30，§8）不會登入，也不用帶來的 session：頁面請他之後從內網登入查看。
- 已登入者申請不用再設密碼，核准時複製的是這個 Account 現有的 hash。
- 聯絡方式存進 `extra`；備註存進 `admin_extra.note`，申請時間存進 `admin_extra.submitted_at`。
- `open` 模式的自動核准以「系統」身分記稽核（沒有 account）。
- **身分**（v0.27）：表單列出 team 所屬 org 的公開身分，可以複選；選了的各建一筆身分申請，由那個身分的 admin 決定，不是審核註冊的人（§2.11）。不公開的身分不會出現在表單上。

### 2.8 主機群組屬性：docker 與 sudo

team admin 以上可以替 user 勾選兩個屬性：`docker`、`sudo`。它們不是 team 裡的 group、沒有 gid，
只代表「這個人在運算節點上要加入本機的對應群組」：

| 屬性 | 節點上加入的本機群組 | 效果 |
|---|---|---|
| `docker` | `docker` | 不必 sudo 就能用 Docker |
| `sudo` | `sudo`（Ubuntu）或 `wheel`（Fedora） | 可以 sudo |

- 屬性隨快照下發。agent 在每台節點上找對應的本機群組：**存在就把人加進去，不存在就略過**，不會替你建群組（§6.3）。
- 兩個屬性都等同該節點的 root（docker 群組可以把主機根目錄掛進容器）。所以只有 team admin 以上能設，
  每次變更都記 audit；自助註冊、批量匯入、user 本人都設不了。
- 屬性是 team 層級的：勾了就在這個 team 的每台節點生效。個別節點要排除，在該節點的 agent 設定關掉（§6.1）。
- `docker`、`sudo`、`wheel` 列為保留字，不能當 username 或 group name，否則節點的 `/etc/group` 會出現兩個同名群組。

**每台機器各自設定（v0.27）**

- 每個人的 docker / sudo 屬性是**預設機器**：沒有自己設定的機器都照它，包括還沒向 portal 回報過的機器。升級前的設定都在這裡。
- 節點（§11.1）可以改成**自己設定**：先複製一份預設當起點，所以切換那一刻機器上什麼都不變，之後再增減；改回照預設時它自己的清單刪除。
- 在 team 的「主機」分頁設定，權限和預設相同（`users.host_groups`，team admin）。節點屬於某個身分時，只有符合身分的人看得到、改得到（§2.11）。
- 快照多了 `machines`：主機名稱對應這台的規則，`host_groups` 是這台每個人的群組，`only` 見 §2.11。agent 用自己的主機名稱（`/proc/sys/kernel/hostname`）挑出那一列套用，沒有就照每個人的屬性。快照仍是整個 team 一份，快取不變。
- 改節點的清單、身分或主機名稱都讓 team serial 加一。

```
GET    /teams/{team}/servers                     # {default: {docker, sudo}, servers: [{id, hostname, seen_at, identity, gpus,
                                                 #   own_host_groups, docker, sudo}]}：users.host_groups
PUT    /nodes/{n}/host-groups                    # {own: true|false}：改成自己設定（先複製預設），或改回預設
PUT    /nodes/{n}/host-groups/{docker|sudo}      # {users: [username]}：整份取代；只有自己設定的節點
```

### 2.9 專案的草稿與審核

建立專案分兩步（v0.25 起）：先寫**草稿**，再**建立**或**提交審核**。v0.24 以前是先建立一個「等待審核」的群組，它在審核前就占用名稱與 gid，也不能有存放區。

- **草稿是什麼**：草稿（`project_drafts`）是專案群組將來的樣子，包括：
  - 名稱（id）、顯示名稱、可見度、用途說明、容量上限、成員；
  - 要建立的**存放區**（`draft_volumes`：在哪個 storage 或哪個存放區底下、名稱、模板）。存放區是專案設定的一部分。
- **草稿不占任何東西**：不分配 gid、不保留名稱、NAS 上不建資料夾、不同步到節點。
  - 兩份草稿可以想要同一個名稱或同一個位置。
  - 草稿裡的存放區別人看不到，也不能在它底下再規劃。
- **規劃存放區時先檢查一次**：
  - 位置要存在而且沒有封存；
  - 草稿的主人要能在那裡建立（照那個位置的「可建立下層」）；
  - 上層存放區要讓其他人進得去（「其他人」不是「無」）。新專案既不是上層的群組，也不是誰的 user group，放在不讓別人進的存放區底下，專案成員會進不去（§10.2 的可達性），所以規劃時就擋下，不等到同意才失敗；
  - 那個位置還沒有同名的存放區，同一份草稿也不能規劃兩次。
- **建立或提交**：
  - team 沒開審核（`teams.group_approval`），或主人有 `groups.manage`：主人直接按「建立」。
  - 開了審核：主人按「提交審核」，交給有 `groups.approve` 的人決定（team admin、審核員，§3.1）。
  - 提交時草稿不能有問題。提交之後主人不能改，要先「撤回修改」。
- **套用的那一刻全部重新檢查**。任何一項不行，就整個不做（一個交易），並列出問題：
  - 名稱已經有群組在用；
  - 存放區的位置已經有同名的，或上層存放區不見了、封存了；
  - 那個位置不再開放建立，或上層改成不讓其他人進入；
  - 主人擁有或加入的群組已到上限；
  - 建立草稿的帳號已經不在。
- **兩份草稿搶同一個名稱或位置**：先通過的那份建好之後，第二份在同意時會被擋下。審核的人可以直接改草稿（改 id、改存放區名稱、移除某個存放區），或退回讓申請人自己改。
- **通過或建立之後**，依序：
  1. 分配 gid，建立專案群組（主人是 owner 與第一個成員）；草稿裡的其他成員收到邀請，接受才加入（v0.38，見下方「加入專案群組要本人同意」）；
  2. 以**建立草稿的人**的身分建立每個存放區，模板照套；
  3. 刪除草稿。

  存放區的資料夾由 jobs 那台機器建立（§10.8）。
- **退回**：可以附原因。申請人在草稿頁、總覽與通知看得到，修改後可以再提交。審核的人也可以直接同意已退回的草稿。
- **刪除**：主人隨時可以刪自己的草稿；有 `groups.manage` 的人也可以。
- **同一個畫面**（v0.27）：草稿頁與專案頁是同一個畫面，建立前後看起來一樣：專案設定（照權限決定能改哪些欄位，其餘列成事實）、成員（owner 排第一）、存放區、上方一列操作。草稿顯示規劃中的存放區與它們的狀態；建立之後才有的 gid、用量與 Quota、GPU、專案群組 admin 只在專案出現。
- **存放區放哪裡**（v0.27）：草稿的「規劃存放區」與專案頁的「建立存放區」走同一條路：到存放區瀏覽頁一層一層點進要放的分類，在那一層按「規劃在這裡」或「在這裡建立」，完成後回到原本的草稿或專案頁。每次只看一層，不會因為專案變多而變成一長串清單；能不能在某一層建立，照那一層的「可建立下層」設定；規劃草稿時，不讓其他人進入的存放區底下不出現「規劃在這裡」，改說明原因。
- **誰看得到草稿**：主人、有 `groups.manage` 的人，以及提交之後有 `groups.approve` 的人。其他人一律 404。
- **數量**：每人在一個 team 最多 20 份草稿，每份最多規劃 50 個存放區。
- **直接建立群組**：開了審核的 team，`POST /teams/{team}/groups` 只有 `groups.manage` 能用；建立存放區時當場新建專案群組（`new_group`）也一樣。
- **升級時**：原本等待審核或被退回的專案群組轉成「已提交」或「已退回」的草稿（含成員），原本的群組刪除。它們從沒同步到節點，也沒有存放區。

```
PATCH  /teams/{team}                             # {group_approval: true|false}：org admin
POST   /teams/{team}/drafts                      # {name, display_name?, visibility?, description?, quota?}：新草稿
GET    /teams/{team}/drafts                      # 看得到的草稿
GET    /drafts/{d}                               # 草稿、規劃的存放區、problems: [{volume?, code, detail}]、
                                                 #   may: {edit, submit, withdraw, create, decide, delete}
PATCH  /drafts/{d}                               # {name?, display_name?, visibility?, description?, quota?}
PUT    /drafts/{d}/members                       # {users: [username]}：主人以外的成員；建立時邀請他們（v0.38）
POST   /drafts/{d}/volumes                       # {storage | parent, name, template?}：不給 = 位置的預設模板，"" = 不用
PATCH  /drafts/{d}/volumes/{v}                   # {name}
DELETE /drafts/{d}/volumes/{v}
POST   /drafts/{d}/submit                        # 主人：提交審核
POST   /drafts/{d}/withdraw                      # 主人：撤回修改
POST   /drafts/{d}/create                        # 主人，不需審核時：回傳建好的專案群組
POST   /drafts/{d}/approve                       # {quota?}：groups.approve；回傳建好的專案群組，有問題時 409
POST   /drafts/{d}/reject                        # {reason?}：退回
DELETE /drafts/{d}
```

**用途說明與容量上限（v0.19）**：每個專案群組多兩個欄位，建立時填，審核的人在等待審核的清單上看得到。

- `description`：這個專案做什麼、要放哪些資料。owner 之後可以改。
- `quota`：容量上限，位元組；**0 = 不限**，沒給就是 **1 TiB**。user group 預設 100 GiB，只有 team admin 能改（§10.11）。
- **超過 1 TiB 或不限要有人同意**：管理員建立的可以直接給；開了審核的 team，使用者可以申請任何數字，審核的人同意時可以改成別的（`POST /drafts/{d}/approve` 帶 `{quota}`）；沒開審核的 team，使用者自己建立的最多 1 TiB，之後由 team admin 調高。建立之後只有 team admin 能改 quota。
- **被退回時**：草稿的 `reason` 在草稿頁、總覽的「我的專案群組」和群組清單都會回給申請人。
- **表單裡的大小**（v0.25）：可以寫 `500GB`、`1TB`、`10TB`、`1.5t` 或只寫數字（GB），1 TB = 1024 GB；`0` 或「不限」是不限。預設填好 `1024 GB`。
- 這個數字怎麼落到 NAS 上見 §10.11：它是每個掛載點上這個專案的預設上限。

**誰看得到哪些群組（v0.24）**

- **私密**（`private`）的專案群組只有它的 owner、admin、成員，以及看得到全部群組的人看得到。看得到全部群組的是有 `groups.manage` 或 `groups.approve` 的人：team admin 與審核員（審核私密的申請要看得到它）。
- 其他人在群組清單上看不到它；用 id 開它的群組頁或存放區清單一律回 404，不透露它存在。
- 其他可見度的群組（含每個人的 user group）team 裡所有人都看得到，和以前一樣。
- 用量頁（§10.11）照同一條規則。
- 這是 portal 上的可見度，不是機密：節點上的 `/etc/group` 列出所有群組與成員（`getent group` 看得到），NAS 上的目錄名稱照目錄權限、`ls -l` 也顯示群組名稱。不能讓人知道的名稱不要拿來當群組名稱。
- **私密專案的 id**（v0.42）：建立專案群組的表單（申請、team admin 建立、子群組、建存放區時順便開新群組）在可見度是私密時，id 預設填 `proj-` 加 8 個隨機小寫英數，節點上只看到這串；顯示名稱只在 portal 上給看得到它的人看。改回其他可見度時，id 照舊跟著名稱走；自己改過 id 就不再自動填。只是網頁的預設值，API 照收任何合法的 id；存放區的名稱（NAS 上的目錄名稱）不受影響。
- 草稿照它自己的規則（見上）：主人、管理群組的人，以及提交後審核的人看得到。
- **清單的順序**（v0.40）：team 的「專案群組」分頁先列自己是 owner 的，再來是 admin、成員，接著是 team-everyone（每個人都在裡面），最後是看得到但不是成員的；同一類照名稱。子群組（v0.42，§2.12）縮排列在上層群組的正下方，總覽的「我的專案群組」也一樣；有子群組的群組前面有三角形，按一下把底下的子群組全部收起來（記在這個瀏覽器上）。上層群組不在清單上時，照自己的類別排。
- **看得出是誰**（v0.41）：顯示 owner 的地方寫成 `username(全名)`，例如 `alice(Alice Wang)`；沒有全名就只寫 username。包括專案群組清單的 Owner 欄、草稿的申請人、專案頁標題的「X 的專案」、user group 頁，以及檔案瀏覽的擁有者欄。全名本來就在 team 的 user 清單上，team 裡每個人都看得到；學號、email、電話照舊不給一般成員看。

**加入專案群組要本人同意（v0.38）**

- **邀請**：管理成員的人（owner、admin、team admin）邀請 team 裡的 user。對方收到通知（`group.invited`），待辦多一項「專案群組的邀請」（§2.10），按「接受」才成為成員；拒絕的話，邀請的人會收到通知。
  - 回覆之前，管理成員的人可以撤回邀請。
  - 已經邀請過的人再邀一次不會重複通知；已經是成員的人不能再邀請。
- **直接加入**：有 `groups.add_members` 的人可以不經同意，把人加進 team 裡任何專案群組（`PUT /groups/{g}/members` 裡多出來的人）。目前只有 team admin 有這個權限，之後也可以放進角色（§3.1）。
  - 其他人用這個 API 加人一律 409，訊息請他改用邀請。
  - 批量匯入（§5）照舊直接寫入成員：那是有 `import.run` 的人在做。
- **移出不需要同意**：管理成員的人照舊可以把人移出，立即生效。
- **草稿的成員**（§2.9）：專案建立時只有主人是成員，草稿裡的其他人收到邀請，邀請人記為建立草稿的帳號。
- **私密群組**：被邀請、還沒回覆的人看得到這個群組的頁面（名稱、說明、成員），看不到它的存放區與計畫；拒絕或被撤回之後就又看不到了。
- **人數上限**：`max_groups_per_user`（§10.5）在接受的那一刻檢查。
- **容器要重啟**（§11.3）：容器裡對應的群組 id 是啟動那一刻的，所以群組變動要重啟才生效。
  - **被移出**：運行中的容器**立刻**重啟。否則容器裡的 root 仍能拿舊群組的權限碰到它的檔案。
  - **加入**（接受邀請或被直接加入）：和 GPU 變動一樣，寬限 5 分鐘再重啟，hub 會通知使用者。接受前的確認視窗會先說明。
- **主機上**：群組成員在登入時才生效（§6.3），已經開著的 ssh session 要重新登入才會變。

```
POST   /groups/{g}/invitations                   # {users: [username]}：邀請；已是成員 409。回傳群組，多了 invited: [username]
DELETE /groups/{g}/invitations/{username}        # 撤回
GET    /me/invitations                           # {invitations: [{group, by, at}]}：我被邀請加入的
POST   /me/invitations/{g}/accept                # 接受：成為成員，回傳群組
POST   /me/invitations/{g}/decline               # 拒絕：204
PUT    /groups/{g}/members                       # 移出照舊；多出來的人要 groups.add_members，否則 409

CREATE TABLE group_invitations (group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
                                user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                                invited_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                                created_at INTEGER NOT NULL, PRIMARY KEY (group_id, user_id)) STRICT;
-- trigger：邀請的人與群組同 team；成為成員時刪掉邀請（直接加入也一樣）
```

**專案須知（v0.25）**

- team 可以寫一份給成員看的專案須知（`teams.project_notes`），例如怎麼取名、存放區怎麼分類、舊資料怎麼搬。
- Markdown 格式，每種語言一份（`zh`、`en`），依介面語言顯示；沒有那個語言時顯示另一種。
- 在「建立專案」左邊的 `?` 與草稿頁打開。
- 由有 `groups.manage` 的人（team admin）在 team 的「設定」分頁編輯，可以先預覽。空白表示拿掉那個語言，每種最多 20000 字。
- 頁面自己把 Markdown 轉成畫面：標題、段落、清單、引言、程式碼、連結。只產生文字節點，連結只允許 http(s)、mailto 與 portal 內的頁面。

```
PUT    /teams/{team}/notes                       # {zh?, en?}：整份換掉；groups.manage
GET    /teams/{team}                             # 多了 project_notes
```

### 2.10 待辦與通知

側邊欄多了「待辦」與「通知」，各帶一個數字；換頁時與每分鐘更新一次。

- **待辦**（有權決定的人才看得到：team admin、審核員）：等待審核的註冊申請與專案草稿（v0.25 起是草稿，§2.9）。不另外存一份，每次從申請本身算出來，所以任何一位審核的人決定之後，所有人的待辦都一起消失。專案草稿可以直接在待辦頁同意（可改容量上限）或退回，也可以打開草稿頁看規劃的存放區與問題；註冊申請連到 team 的「註冊審核」分頁，在那裡可以改帳號名稱與 uid。
  - **專案群組的邀請**（v0.38，§2.9）：被邀請的人自己的待辦，可以直接接受或拒絕。所以側邊欄的「待辦」在有權決定的人以外，只要有待辦也會出現。
- **通知**（每個 portal 帳號一份，存在 `notifications`）：我的註冊被同意或退回（附原因）；我提交的專案草稿被同意（審核時改了容量會註明，連到建好的群組）或退回（附原因，連到草稿）；我被加進或移出某個專案群組（註明是誰）；我被邀請加入專案群組（`group.invited`），以及我邀請的人接受或拒絕（`invitation.accepted`、`invitation.declined`，v0.38）；我要求的 NAS 工作（改名、刪除、封存、還原、永久刪除、匯入、修正權限）完成、失敗或取消。自動排的「計算大小」不通知。
- **有東西等著審核時，通知能審的人**（v0.33）：註冊申請（`registration.asked`）、送審的專案草稿（`group.asked`）、身分申請（`identity.asked`）、沒有自動核准的 GPU 計畫或變更（`gpu.asked`，只給看得到整個計畫的人）。對象和待辦用同一套權限檢查（每個帳號照它的權限算一次），申請人自己不通知。
- **不通知自己做的事**：例如審核的人不會收到自己退回的通知。
- 每則有已讀／未讀；點了就標為已讀並前往相關頁面，也可以全部標為已讀。每個帳號只保留最近 200 則。
- **瀏覽器通知**（v0.33，Web Push）：通知頁的「開啟瀏覽器通知」讓這個瀏覽器跳出新的通知，沒開著 portal、在外網也收得到。每個瀏覽器分別開啟（每個帳號最多 10 個）。
  - 訊息經過瀏覽器廠商的推播服務（Chrome 是 Google、Firefox 是 Mozilla、Safari 是 Apple、Edge 是 Microsoft）送到瀏覽器，所以瀏覽器不必連得到 portal：用內網的 `sso-in` 開啟的，在外網一樣收得到。內容用瀏覽器的金鑰加密（RFC 8291），推播服務讀不到；server 用自己的金鑰（VAPID，RFC 8292，第一次啟動時產生，存在 `push_key`）簽章。
  - **點通知**開 `PORTAL_PUBLIC_URL`（公網名稱）的對應頁面；沒設的話開瀏覽器開啟通知時的網址。在外網只能看到「請從內網登入」，通知的內容本身已經說了是什麼事。
  - server 每 3 秒把還沒送的通知送出（`notifications.pushed_at`），沒有瀏覽器的帳號直接略過；超過一小時的不再送。推播服務說瀏覽器已經不在（404、410）就刪掉，連續失敗 20 次也刪掉。
  - server 只送到這幾家的推播服務（`fcm.googleapis.com`、`*.notify.windows.com`、`*.push.services.mozilla.com`、`*.push.apple.com`），別的網址不收，免得被拿來從 server 打內網。
  - 瀏覽器端是 `/sw.js`（service worker）；通知文字和網頁共用 `/assets/notice.js`，照開啟時的語言寫。需要 HTTPS 的正式憑證：用 IP 位址連線時不能開；iPhone 要先把網站加到主畫面。
- 還沒有寄 email（帳號已經有 email 欄位，之後可以接上）。
- **身分與 GPU**（v0.27）：身分申請進那個身分的 admin 的待辦；伺服器與 GPU 的申請進有 `gpus.approve`、而且看得到整筆的人的待辦，並列出重疊（§11.4）。`/me/todo` 的 kind 多了 `identity` 與 `gpu`。

```
GET  /me/badges                                   # {unread, todo}：側邊欄的兩個數字
GET  /me/todo                                     # {items: [{kind: registration|group|invitation, team, id, name, by, at, detail, link}]}
GET  /me/notifications?limit=50&before=<id>      # {unread, items: [{id, kind, data, link, created_at, read}]}，新的在前
POST /me/notifications/read                       # {ids?}：不給 ids 就是全部；回 {unread}
GET  /push/key                                    # {key}：server 的 VAPID 公鑰（base64url），給瀏覽器訂閱用
PUT  /me/push                                     # {endpoint, keys: {p256dh, auth}, lang?: zh|en, origin?}：這個瀏覽器開啟通知
DELETE /me/push                                   # {endpoint}：關閉
GET  /sw.js、/assets/notice.js                    # service worker 與通知文字；和首頁一樣，外網也拿得到
```

### 2.11 身分（v0.27）

**身分**（identity）是 org 層的一種特殊群組，例如碩士生、博士生、sono collaborator。資源可以指定屬於某個身分，只有這個身分的成員拿得到、看得到；在專案群組裡也不能繞過。一個人可以有多個身分。

> §2.1 的 Account 與 User 是帳號的兩層；這裡的身分是另一件事：這個人具備什麼資格。

- **屬於誰**：身分與它的成員都在 org 層。成員是 portal 帳號（Account），不是某個 team 的 User，所以一個人在 org 內每個 team 都帶著同樣的身分。用 `users.account_id` 對到 User；沒有綁帳號的 User 沒有任何身分。
- **gid**：每個身分有一個 gid，從 org 的身分範圍分配（`org_ranges`，org admin 在組織頁設定，不能和 org 內任何 team 的 range 重疊，資料庫 trigger 也擋）。在節點與 NAS 上的名稱是 `id-<key>`；`id-` 開頭保留給身分，不能當 username 或 group name。目前只有 portal 用到它，掛載點的 NAS 隔離（見下）做的時候才同步到節點。
- **到期**：成員可以設到期日（畢業、合作結束）。過了就不算成員，不必有人去刪。到期前 14 天通知本人與這個身分的 admin，可以續期。
- **預設身分**（v0.27）：org admin 可以把一個身分設成組織的預設身分（例如 `lab`）。所有組織成員（在組織的任何 team 有 user 的帳號）都帶著它，不必也不能另外加人、申請，註冊表單也不列它。主機與掛載點沒有指定身分時就是它（設成它等於不指定），網頁上顯示它的名字，不再寫「不限」；單張 GPU 可以明確指定它，例如把 phd 節點上的一張卡開給所有人。

**誰管什麼**：和 team admin 分開。

| 能力 | system | org admin | 身分 admin | team admin | 一般人 |
|---|---|---|---|---|---|
| 新增、刪除身分；改名稱、說明、是否公開 | ✅ | ✅ | | | |
| 指派身分 admin | ✅ | ✅ | | | |
| 加入或移除成員、設到期日、審核身分申請 | ✅ | ✅ | ✅（自己管的身分） | | |
| 把資源歸給身分（GPU 節點、掛載點） | ✅ | ✅ | | ✅（只限 GPU 與節點，自己有的身分，§11.1） | |
| 申請公開的身分 | | | | | ✅ |

- **team admin 沒有特權**：team admin 自己有哪些身分，就只看得到、管得到那些身分的資源，也不能給任何人身分。他有某個身分時，可以改屬於那個身分的 GPU 與節點的設定，包括改歸自己有的其他身分或改成不限（§11.1）。要讓某位 team admin 管某個身分的成員，由 org admin 另外把他設成那個身分的 admin。
- **身分 admin** 只管成員名單（`identity_admins`，每個身分各一份），不會因此成為成員；看得到哪些資源照成員資格。他可以把自己加進成員。
- **org admin**（與 system admin）看得到 org 內所有身分與資源，因為資源要由他歸給身分。

**公開與不公開**

- 每個身分有 `public`。**公開**的身分出現在註冊表單與帳號頁的「申請身分」上；不公開的只能由 org admin 或身分 admin 直接加人。
- 身分清單是內部資訊。註冊表單人人看得到，所以表單與 `GET /register/{team}` 只列公開的身分，而且只有 key 與名稱。
- **誰看得到身分**：org admin 看全部；身分 admin 看自己管的，含成員名單；其他人只看到自己有的與公開的，看不到成員名單。不公開的身分對其他人一律 404。
- 這是 portal 上的可見度。身分同步到節點之後（掛載點隔離那一期），節點上 `getent group` 看得到 `id-<key>` 與成員，和 §2.9 的群組一樣。

**申請身分**

- **註冊時**：表單列出 team 所屬 org 的公開身分，可以複選，也可以不選。送出時每個選了的身分各建一筆身分申請（`identity_requests`），進那個身分的 admin 的待辦（§2.10）。審核註冊的人（team admin、審核員）不決定身分。
- 註冊被退回時，一起送出的身分申請也撤銷。身分申請可以比註冊先通過：身分屬於帳號，帳號在申請註冊時就有了。
- **帳號頁**：已經有帳號的人也可以申請公開的身分，走同一個流程。
- 核准時可以設到期日。退回時可以附原因，申請人會收到通知。

**資源怎麼看身分**

- 資源可以屬於**一個**身分（`identity_id`；NULL 是不限），由 org admin 設定；GPU 與節點也可以由有那個身分的 team admin 設定（§11.1）。
- 規則：資源屬於身分 X，就只有 X 的成員（未到期）拿得到、看得到；org admin 看得到也管得到。team admin、審核員、專案群組的成員都沒有例外。看不到的資源，用 id 打開一律 404。
- 目前用到身分的資源：主機、GPU 節點與單張 GPU（§11），以及掛載點（見下）。
- **主機**（v0.27）：節點屬於身分 X 時，只有 X 的成員能登入那台。其他人的帳號照樣同步（檔案顯示得出名字），但在那台被鎖住：密碼前加 `!`、帳號過期、沒有 ssh key、沒有 docker / sudo。快照的 `machines` 帶 `only`（那台能登入的 username）；身分成員變動或到期都讓 org 內 team 的 serial 加一（到期由 server 每分鐘檢查，`identity_members.ended_seen`）。GPU 照舊跟著節點的身分。

**掛載點的身分隔離**

- 一個掛載點最多屬於一個身分（`mount_points.identity_id`），由 org admin 設定（team 的「Storage」分頁）。隔離單位是掛載點，不是 storage：同一個 NFS 掛載裡的 storage 之間 `mv` 是同一個檔案系統內的改名，瞬間完成；如果每個 storage 各 bind 一次，`mv` 會變成整份複製。
- 分三層，目前做了前兩層的 portal 這邊：
  1. **網頁**（已完成）：不是成員的人看不到這個掛載點，以及它上面的 storage、存放區、NAS 工作、檔案、用量與 quota，一律 404；team admin 也一樣。草稿不能把存放區規劃在那裡。
  2. **節點上的檔案**（已完成）：`portal-agent` 寫 `/var/lib/account-agent/mounts.json`：team 的每個掛載點、它在這台節點上掛在哪裡（agent 從 mountinfo 找：掛載點本身，或它上層、下層的 NFS 掛載），以及每個人能用哪些。能用的照身分與到期時間，被鎖定的人沒有。
  3. **容器**（還沒做）：code-server-hub 的 `conf_storage.py` 讀 `mounts.json`，`/data` 照舊整個 bind，再拿一個空目錄蓋住這個人不能用的掛載點。蓋住只是讓人看不到；容器的 root 沒有 `CAP_SYS_ADMIN`，拆不掉。hub 目前只在 GPU 變了才立刻重算，掛載變了要等每 10 分鐘的全部重算，到時 hub 要能讓推送也標記「掛載變了」。
  4. **NAS**（還沒做）：身分的 gid 同步到節點，成員是這個 team 裡帳號有這個身分的 User；NAS 上掛載點最上層的目錄改成 `root:id-<key> 0750`，`portal_nfs` 清單多一行，讓群組超過 16 個的人也進得去。這樣直接登入主機的人也擋得住。

```
GET    /orgs/{org}/identities                    # 看得到的身分：[{id, key, gid, name_zh, name_en, description, public, admin, member, expires_at}]
POST   /orgs/{org}/identities                    # {key, name_zh, name_en, description?, public}：org admin；gid 從 org 的身分範圍分配
PATCH  /identities/{i}                           # {name_zh?, name_en?, description?, public?}：org admin
DELETE /identities/{i}                           # org admin；還有資源屬於它時拒絕
PUT    /identities/{i}/admins                    # {accounts: [login]}：整份取代；org admin
GET    /identities/{i}/members                   # [{login, display_name, expires_at, note, added_by, added_at}]：org admin、這個身分的 admin
PUT    /identities/{i}/members/{login}           # {expires_at?, note?}：加入，或改到期日
DELETE /identities/{i}/members/{login}
POST   /identities/{i}/requests                  # {note?}：本人申請公開的身分
GET    /identities/{i}/requests                  # 待審的身分申請：org admin、這個身分的 admin
POST   /identity-requests/{r}/approve            # {expires_at?}
POST   /identity-requests/{r}/reject             # {reason?}
PUT    /orgs/{org}/identity-range                # {lo, hi}：org admin；不能和 org 內 team 的 range 重疊
PUT    /orgs/{org}/default-identity              # {identity: id | null}：org admin；GET /orgs/{org}/identities 多了 default
GET    /me                                       # 多了 identities: [id]（現在有的）、identity_admin_of: [id]
GET    /me/identities                            # {managed, held, requests, open}：管理的、有的、申請過的、可以申請的公開身分
DELETE /identity-requests/{r}                    # 撤回自己還在等的申請
PATCH  /mounts/{m}                               # {identity: id | null}：org admin
GET    /register/{team}                          # 多了 identities: [{key, name_zh, name_en}]：只有公開的
POST   /register/{team}                          # 多了 identities: [key]

CREATE TABLE org_ranges (org_id INTEGER PRIMARY KEY REFERENCES orgs(id) ON DELETE CASCADE,
                         lo INTEGER NOT NULL, hi INTEGER NOT NULL, CHECK (lo >= 1000 AND lo <= hi)) STRICT;
CREATE TABLE identities (id INTEGER PRIMARY KEY, org_id INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
                         key TEXT NOT NULL,      -- ^[a-z][a-z0-9_-]{0,28}$；節點上叫 id-<key>
                         gid INTEGER NOT NULL, name_zh TEXT NOT NULL, name_en TEXT NOT NULL,
                         description TEXT NOT NULL DEFAULT '', public INTEGER NOT NULL DEFAULT 0,
                         created_at INTEGER NOT NULL, UNIQUE (org_id, key), UNIQUE (org_id, gid)) STRICT;
CREATE TABLE identity_admins (identity_id INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
                              account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                              PRIMARY KEY (identity_id, account_id)) STRICT;
CREATE TABLE identity_members (identity_id INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
                               account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                               expires_at INTEGER, note TEXT NOT NULL DEFAULT '',
                               added_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL, added_at INTEGER NOT NULL,
                               PRIMARY KEY (identity_id, account_id)) STRICT;
CREATE TABLE identity_requests (id INTEGER PRIMARY KEY,
                                identity_id INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
                                account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                                registration_id INTEGER REFERENCES registration_requests(id) ON DELETE SET NULL,
                                note TEXT NOT NULL DEFAULT '',
                                status TEXT NOT NULL CHECK (status IN ('pending','approved','rejected','cancelled')),
                                reason TEXT NOT NULL DEFAULT '', decided_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                                created_at INTEGER NOT NULL, decided_at INTEGER) STRICT;
CREATE UNIQUE INDEX identity_requests_pending ON identity_requests(identity_id, account_id) WHERE status = 'pending';
```

### 2.12 子群組（v0.42）

一個私密專案底下要再分幾組人、各組的資料互相看不到時，用子群組。例：私密專案 `antispoof` 底下有 dataset 與 code 兩組。兩組的人都進得去 `antispoof` 的存放區，但 dataset 的人進不了 code 的存放區，code 的人也進不了 dataset 的。

```
AITech/Project0001/Antispoof/      antispoof        其他人：無；成員 = 自己的成員 + 兩個子群組的成員
├── Dataset/                       antispoof-data   其他人：無；只有 dataset 組
└── Code/                          antispoof-code   其他人：無；只有 code 組
```

- **子群組就是專案群組**，只是多記一個上層群組（`group_parents`）。它有自己的 gid、成員、admin、owner、存放區與計畫，在節點上是一個普通的群組。
- **成員往上併**：
  - 子群組的成員也算上層群組的成員。上層再往上也一樣，不限層數。
  - 節點上，`/etc/group` 裡上層那一行會列出他們，agent 不用改。
  - portal 裡每一處都把他們算成員：存放區權限、在開放給成員建立的地方建立存放區、看不看得到私密群組、伺服器與 GPU 的計畫。
  - 反過來不成立：上層群組自己的成員不會自動進子群組。要看子群組的資料，就把自己加進子群組。
- **最多一個上層群組**，所以整體是一棵樹，也不能放到自己或自己的子群組底下（DB 的 trigger 擋）。
  - 兩個上層或循環沒有意義：成員往上併，A、B 互為子群組就等於同一群人。
  - 上層關係放在獨立的表。之後要允許多個上層，拿掉限制即可，不用搬資料。
- **只有專案群組**：user group 與 team-everyone 不能有上層，也不能當上層。等待審核或被退回的群組不能開子群組。
- **誰開子群組**：上層群組的 owner、admin，或 team admin。
  - 開的人成為 owner 和第一個成員；team admin 開的照一般群組，可以另外指定 owner。
  - **不用審核**：即使 team 開了專案審核（§2.9）也一樣，因為它屬於已經審過的專案。但仍然算進開的人的 `max_owned_groups`。
  - 可見度預設和上層相同。
- **誰管理子群組**：它自己的 owner 與 admin，加上上層群組的 owner 與 admin。
  - 後者對子群組有 owner 的權限：管 admin、管成員、管存放區、轉移存放區。往下不限層數。
  - 後者也能把子群組交給 team 裡另一個人當 owner，受那個人的 `max_owned_groups` 限制。不能讓子群組沒有 owner。
- **存放區**：上層群組的「其他人：無」存放區底下，可以放子群組的存放區（§10.2「必須走得到」）。
  - 子群組的成員都是上層的成員，所以走得到；子群組的存放區本身，只有子群組的成員進得去。
  - 網頁上，其他子群組的人只看得到名稱、點不進去，和在 NAS 上 `ls` 的結果一樣（§10.9）。
- **掛到別的群組底下要兩邊都有權限**：這個群組的 owner，加上上層群組的 owner 或 admin；team admin 一個人就可以。
  - 這個群組那一邊要 owner、admin 不夠：掛上去之後，上層的管理者會取得它的 owner 權限，admin 不能替 owner 做這個決定。
  - 網頁上，在上層群組頁按「加入現有群組」，或在群組自己的頁面改「上層群組」。
  - 掛上去之後，它的成員不用另外同意就算上層的成員；運行中的個人容器和直接加入一樣，5 分鐘後重啟。
- **移出只要一邊**：這個群組的 owner，或上層群組的 owner、admin（他們本來就對它有 owner 的權限），和離開群組不需要同意一樣。移出後它回到最上層，成員的容器立刻重啟。
- **會讓存放區走不到時拒絕**：掛到別處或移出時都檢查，例如子群組的存放區還在原本上層的私密存放區底下。
- **刪除**：還有子群組的群組不能刪，要先刪掉或移走子群組。子群組刪掉後，它的成員不再經由它算上層的成員。
- **群組數上限**：`max_groups_per_user`（§10.5）算的是展開後的群組數。加入子群組等於同時加入它的上層，一起算。
- **節點與核心模組不用改**：
  - 路徑由節點一層一層查，每一層核心模組都換上該目錄的 group 當主要 gid（§10.7），NAS 每次只檢查一個目錄或檔案。
  - 所以即使專案與子群組都排在 16 個附加群組之外，照樣進得去。
  - 只在子群組、不在專案的人會被專案的目錄擋住，這也是成員必須往上併的原因。
  - 模組的測試（`kmod/portal_nfs/test/suite.sh`）包含這個情境，在核心 6.8 與 7.0 上通過。
  - NAS 的匯出若開了 `subtree_check`，NAS 會另外檢查每一層上層目錄，群組超過 16 個的人可能被擋。Linux 預設不開；這個情況沒有測過。

```
POST   /teams/{team}/groups   {…, parent}        # parent：上層群組的 id，開子群組；沒給 visibility 時照上層
PUT    /groups/{g}/parent     {parent: id|null}  # 放到別的專案群組底下：這個群組的 owner 加上新上層的 owner 或 admin；
                                                 # null 回到最上層：任一邊；team admin 都可以
PUT    /groups/{g}/owner      {user}             # 子群組：上層群組的 owner 與 admin 也可以，不能給 null
GET    /groups/{g}                               # 多了 parent_id、parent（看得到時）、subgroups（看得到的）、
                                                 # all_members（自己的成員加上子群組的成員）；清單裡的每個群組都有 parent_id

CREATE TABLE group_parents (group_id INTEGER PRIMARY KEY REFERENCES groups(id) ON DELETE CASCADE,
                            parent_id INTEGER NOT NULL REFERENCES groups(id)) STRICT;
CREATE VIEW group_below (group_id, below_id) AS …       -- 每個群組與它底下的每一層，含自己
CREATE VIEW group_members_all (group_id, user_id) AS …  -- 自己的成員加上所有子群組的成員；給節點的就是這個
```

---

## 3. 角色與權限矩陣

角色向下繼承：上層 admin 擁有其 scope 內所有下層能力。

| 能力 | system | org admin | team admin | group owner | group admin | user 本人 |
|---|---|---|---|---|---|---|
| Org CRUD、指派 org admin | ✅ | | | | | |
| Team CRUD、指派 team admin、**設定 ranges** | ✅ | ✅ | | | | |
| resource.team_id 重新指派（team 懸空後） | ✅ | ✅ | | | | |
| User CRUD（可指定 uid/gid）、重設密碼、綁定 Account | ✅ | ✅ | ✅ | | | |
| Group CRUD、指派 owner/admins、機器 token、批量匯入 | ✅ | ✅ | ✅ | | | |
| 審核註冊申請（approve / reject、改 username、配 uid） | ✅ | ✅ | ✅ | | | |
| 設定 user 的 docker / sudo 屬性（§2.8） | ✅ | ✅ | ✅ | | | |
| resource.group_id 重新指派（group 懸空後） | ✅ | ✅ | ✅ | | | |
| 管理 group admins 名單 | ✅ | ✅ | ✅ | ✅ | | |
| 邀請成員、撤回邀請、移出成員（§2.9，v0.38） | ✅ | ✅ | ✅ | ✅ | ✅ | |
| 開子群組、把子群組交給別人當 owner（§2.12，v0.42）；之後對子群組有 owner 的權限 | ✅ | ✅ | ✅ | ✅ | ✅ | |
| 把群組放到別的專案群組底下（§2.12） | ✅ | ✅ | ✅ | ✅（要兩邊：這個群組的 owner，加上新上層的 owner 或 admin） | 新上層那一邊 | |
| 把子群組移回最上層（§2.12） | ✅ | ✅ | ✅ | ✅（子群組或上層的 owner） | ✅（上層的 admin） | |
| 不經同意直接加入成員（`groups.add_members`） | ✅ | ✅ | ✅ | | | |
| 接受或拒絕加入專案群組的邀請 | | | | | | ✅ |
| 管理 group 的存放區：建立、改權限、封存、解除封存（§10.6） | ✅ | ✅ | ✅ | ✅ | ✅ | |
| 把存放區轉給別的 group | ✅ | ✅ | ✅ | ✅（兩邊都是 owner） | | |
| 代表 group 申請、編輯、撤回、結束伺服器與 GPU 的計畫（§11.2） | ✅ | ✅ | ✅ | ✅ | ✅ | 自己的 user group；被給「申請計畫」的成員 |
| 改自己密碼 / ssh keys / 基本資料 | | | | | | ✅ |
| 新增或刪除身分、指派身分 admin（§2.11） | ✅ | ✅ | | | | |
| 把資源歸給身分；改 GPU 與節點的設定（§11.1） | ✅ | ✅ | ✅（只限 GPU 與節點，自己有的身分） | | | |
| 管理身分成員（身分 admin 也可以，限自己管的身分） | ✅ | ✅ | | | | |

設計決策：**ranges 由 org admin 設定**（team 建立/編輯時），team admin 只能在範圍內操作——
range 是 org 分配給 team 的資源，讓 team admin 自己改等於沒有隔離。

**group 的單項權限**（v0.34，`group_entitlements`）：owner、admin、member 之外，管理成員的人（owner、admin、team admin）可以把單項權限給某些成員。目前只有「申請計畫」（`plans`）：拿到的成員和 owner、admin 一樣能代表專案申請、編輯、撤回、結束伺服器與 GPU 的計畫，但不能管成員或存放區。只能給成員，離開 group 就失去；特殊群組（user group、team-everyone）的成員固定，不能給。

**身分和 team admin 分開**（v0.27）：team admin 對身分沒有特權，只看得到自己身分的資源，也不能給人身分；身分的成員由各身分的 admin 管（§2.11）。他有某個身分時，可以改屬於那個身分的 GPU 與節點的設定（§11.1）。

角色儲存：`accounts.is_system_admin` flag + `org_admins(org_id, account_id)` +
`team_admins(team_id, account_id)`；group owner/admins 參照 **User**（他們本來就得是 team 成員），
其 portal 權限經由 user → account 連結生效。

### 3.1 角色：權限、角色、綁定

權限系統採用常見的三段式（Kubernetes RBAC、雲端 IAM 都是這個形狀）：**權限**是一件可以做的事；**角色**是一組權限加上名稱；**綁定**把角色交給某個 portal 帳號，並限定在一個範圍內（目前是 team）。

- **權限**（寫死在程式裡，新增功能時新增）：`users.manage`、`users.host_groups`、`groups.manage`、`groups.approve`、`registrations.decide`、`tokens.manage`、`import.run`、`audit.view`，v0.27 起多了 `gpus.approve`（§11.2），v0.38 起多了 `groups.add_members`（不經同意把人加進專案群組，§2.9）。每個需要管理權的動作對應一個權限，判斷仍然集中在 `authorize` 一處。
- **原有的管理員不變**：system admin、org admin、team admin 仍然記在各自的表裡，等於在自己的範圍內擁有全部權限，不需要綁定。上表（§3）對他們照舊成立。
- **角色**是資料列（`roles`），不是寫死的 enum。內建兩個：`reviewer`（審核員：`registrations.decide`、`groups.approve`）與 `auditor`（稽核員：`audit.view`）。之後要有「只能管 user」「只能管 token」之類的角色，新增一列就行，程式不用改。
- **綁定**（`role_bindings`）：角色、帳號、team。由 team admin 指派；角色本身不能指派角色。帳號不必是那個 team 的 user：綁了角色就看得到那個 team。
- **目前沒做的**：自訂角色的管理介面（現在只能改資料庫）；org 範圍的綁定；把 `groups.manage` 再拆細（存放區、quota、掛載點目前都算在它或 team admin 底下）。資料結構已經容得下這些。

```
GET    /roles                                    # {roles: [{key, name, description, permissions, builtin}], permissions: [...]}
GET    /teams/{team}/roles                       # {角色 key: [login, …]}；team admin
PUT    /teams/{team}/roles/{role}                # {accounts: [login, …]}：這個角色在這個 team 的持有人，整份取代
GET    /me                                       # 多一個 team_perms：{team id: [權限, …]}

CREATE TABLE roles (key TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
                    permissions TEXT NOT NULL,   -- JSON 陣列
                    builtin INTEGER NOT NULL DEFAULT 0) STRICT;
CREATE TABLE role_bindings (role_key TEXT NOT NULL REFERENCES roles(key) ON DELETE CASCADE,
                            account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                            team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                            created_at INTEGER NOT NULL, PRIMARY KEY (role_key, account_id, team_id)) STRICT;
```

---

## 4. API 設計

### 4.1 Management API（`/api/v1`，session cookie 或 PAT，RBAC 全在 server 端）

```
POST   /auth/login  /auth/logout
GET/PATCH /me                        # 基本資料
PUT    /me/password                  # 改密碼（需舊密碼）
GET/POST/DELETE /me/ssh-keys
GET/POST/PATCH/DELETE /accounts                  # Account（portal 登入身分）；system admin。PUT /accounts/{a}/password 重設：
                                                 #   portal 密碼與綁定的機器帳號密碼一起改，帳號的登入全部登出（v0.33）；
                                                 #   {password, revoke_passkeys?} 可一併移除他的 passkey（v0.35）
                                                 #   PATCH {disabled: true|false} 停用或重新啟用（v0.39，§2.1）；回傳多了 disabled_at
POST   /auth/passkey/options          # 登入用的 challenge：{challenge, rp_id, origins, timeout}（v0.35，§8）
POST   /auth/passkey/login            # {id, client_data_json, authenticator_data, signature, user_handle?}（base64url）：同 /auth/login
GET    /me/passkeys                   # {enabled, rp_id, origins, passkeys: [{id, name, alg, transports, synced, created_at, last_used_at}]}
POST   /me/passkeys/options           # {password}：建立用的 challenge、rp、user、algorithms、exclude
POST   /me/passkeys                   # {client_data_json, attestation_object, transports?, name?}
PATCH/DELETE /me/passkeys/{id}        # {name}：改名；移除

# 自助註冊（team registration_mode 開啟時，§2.7）
GET    /register/{team}                   # 註冊頁 metadata（mode、需填欄位；v0.30 加 trusted_network）
POST   /register/{team}                   # 申請：未登入者同時建 Account；信任的網路以外只有這兩個端點開著（§8）
GET    /teams/{team}/registrations        # pending 佇列
POST   /teams/{team}/registrations/{id}   # {action: approve|reject, uid?, username?}

# 依角色 scope 過濾
GET/POST/PATCH/DELETE /orgs
GET/POST/PATCH/DELETE /orgs/{org}/teams          # PATCH 含 ranges、home_pattern、default_shell
PUT    /teams/{team}/admins
GET/POST/PATCH/DELETE /teams/{team}/users        # POST 可帶 uid/gid，省略則自動配號（range 內最小可用）
PUT    /teams/{team}/users/{u}/password          # admin 重設：只改機器密碼，不動綁定的 portal 帳號（不能藉此登入別人的 portal）
POST   /teams/{team}/users/bulk                 # {action: lock|unlock|delete|link, users: [id…]}，同一交易，一人失敗整批不動；link = 綁定 login 同 username 的帳號（沒有就建、沒人在用的接回）
PUT    /teams/{team}/users/{u}/host-groups       # {host_groups: ["docker","sudo"]}，team admin 以上（§2.8）
PUT    /teams/{team}/users/{u}/account           # {login} 綁定 Account，null 解除
GET/POST/DELETE /teams/{team}/users/{u}/ssh-keys # 代管未認領 user 的 ssh key
GET/POST/PATCH/DELETE /teams/{team}/groups       # user group 拒絕 DELETE/改 gid/改 owner；team-everyone 拒絕 DELETE/改名（不變量 10）
                                                 # kind：user | everyone | normal
                                                 # name = id（節點上的群組名稱，^[a-z_][a-z0-9_-]{0,31}$）；display_name = 名稱，可有大寫、空白、. 與中文，owner 也能改
PUT    /groups/{g}/members  /groups/{g}/admins  /groups/{g}/owner   # user group 與 team-everyone 一律 422（v0.32）
PUT    /groups/{g}/parent                        # {parent: id|null}：子群組的上層（v0.42，§2.12）；掛上去要兩邊都有權限，移出任一邊
                                                 # members 加人要 groups.add_members，其他人用邀請（v0.38，§2.9）
GET/POST/PATCH/DELETE /resources                 # 指派時檢查範圍鏈
# storage、存放區、模板的端點見 §10.6
GET/POST/DELETE /teams/{team}/tokens             # 機器 token，明文只顯示一次
POST   /teams/{team}/import/preview              # body: {source: posix|sheet, …, target}，textbox 貼上的純文字（§5.1、§5.4）
POST   /teams/{team}/import/commit               # 重送同一份文字 + plan_digest + decisions（§5.3）
GET    /audit?scope=...
```

- 路徑裡的 `{team}`、`{u}`、`{g}` 是數字 id。集合用 `GET` / `POST`，單一項目用 `/…/{id}` 的 `GET` / `PATCH` / `DELETE`。成員以 username 指名，Account 以 login 指名。
- 登入後的 session 是一個隨機 token：瀏覽器走 cookie（`HttpOnly`、`SameSite=Strict`、`Secure`），腳本可以把同一個 token 放進 `Authorization: Bearer`。資料庫只存它的 SHA-256，12 小時到期。PAT 尚未實作。
- `PUT /me/password` 同時改 Account 的密碼與它連結的每個 user 的機器密碼，並結束其他 session。admin 重設 user 密碼只改機器密碼，不動連結的 Account：否則 team admin 重設一個 user 就能登入別人的 portal 帳號。
- 建 user 時可以帶 `new_account`，一併建立 Account 並綁定，兩邊是同一個密碼。一個 Account 在一個 team 只能連結一個 user。

### 4.2 Sync API（機器用，`/sync/v1`，Bearer team token）

單一快照端點，整包下發：

```
GET /sync/v1/snapshot
Authorization: Bearer apt_xxxxxxxx
If-None-Match: "42"          → 304 Not Modified（serial 未變）
```

```json
{
  "serial": 42,
  "team": {
    "name": "nlplab",
    "uid_ranges": [[5000, 5999]],
    "gid_ranges": [[6500, 6599]],
    "home_pattern": "/home/{username}",
    "default_shell": "/bin/bash"
  },
  "users": [
    {"username": "alice", "uid": 5001, "gid": 5001,
     "crypt_hash": "$6$rounds=...$...", "locked": false,
     "gecos": "Alice Wang", "home": null, "shell": null,
     "password_changed_days": 20659,
     "ssh_keys": ["ssh-ed25519 AAAA... alice@laptop"],
     "host_groups": ["docker"]}
  ],
  "groups": [
    {"name": "alice", "gid": 5001, "kind": "user", "members": []},
    {"name": "gpu",   "gid": 6501, "kind": "normal", "members": ["alice", "bob"]}
  ]
}
```

- `serial`：team 級單調遞增版本號，users/groups/members/ssh_keys/host_groups/ranges 任何異動由 trigger +1，
  同時當 ETag 用，客戶端輪詢成本趨近於零。
- Token：`apt_` + 32 bytes random，DB 只存 SHA-256，可撤銷、記 `last_used_at` 供稽核。
- 快照含 shadow hash，**必須全程 TLS**。

---

## 5. 批量匯入（貼上試算表或 passwd / shadow / group）

兩段式：`preview`（純解析、不落庫）→ 管理者勾選 → `commit`（單一 transaction）。
輸入一律是**貼進 textbox 的純文字**，沒有檔案上傳端點。

來源有兩種，同一頁以分頁切換：**passwd / shadow / group**（§5.1–5.3）與**試算表**（§5.4）。兩種都能選匯入目標（只建 User，或同時建 Account 並綁定），遇到已存在的 user 都要詢問後才覆寫（§5.5）。

### 5.1 匯入頁：textbox 直接貼上

portal 匯入頁 `/teams/{team}/import`（team admin 以上，§3）有三個 textbox。
管理者在舊機器上 `cat /etc/passwd`、`sudo cat /etc/shadow`，整份複製貼上即可：

```
匯入帳號 · team nlplab
════════════════════════════════════════════════════════
/etc/passwd
│ root:x:0:0:root:/root:/bin/bash
│ daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
│ alice:x:5001:5001:Alice Wang:/home/alice:/bin/bash
│ bob:x:5002:5002::/home/bob:/bin/zsh

/etc/shadow
│ root:*:20000:0:99999:7:::
│ daemon:*:20000:0:99999:7:::
│ alice:$y$j9T$Fq3...$Wk1...:20659:0:99999:7:::
│ bob:!:20400:0:99999:7:::
│ carol:$6$Xy9...                    ← 第 5 行：欄位數不符

/etc/group（選填）
│

匯入目標  (•) 只建 User   ( ) 同時建 Account 並綁定      [ 預覽 ]
```

- 三個 textbox 各自獨立、任一可空。最常見的是只貼 passwd + shadow：group 留空時，
  每個 user 只會有自己的 user group，primary gid 不是自己 uid 的依 §5.2 第 4 點處理。
- **整份貼上，不必先過濾**：`root`、`daemon`、`nobody` 這類系統帳號與範圍外的行，
  preview 會歸為 `skipped_out_of_range`，列出但不可勾。
- 只貼 passwd、不貼 shadow：全部 user 匯入成**沒有密碼**（hash 為 `!`），但**不鎖定**：仍可用 ssh key 登入，之後由 admin 重設密碼。
- shadow 行在本次 passwd 找不到同名 user → `orphan_shadow`，列出警告、不可勾。
  要更新現存 user 的 hash，就連同它的 passwd 行一起貼上，並在 `conflict` 選 `update_password`（§5.5）。
- passwd 第 2 欄不是 `x` 而是 hash（沒用 shadow 的舊系統）→ 當作該 user 的 hash；
  兩邊都有時以 shadow 為準。
- 可以把檔案拖進 textbox：前端用 FileReader 讀成文字填入，仍然是同一個 textbox。
  後端只收文字，不存在第二條上傳路徑。
- textbox 一律設 `spellcheck="false"`、`autocomplete="off"`：瀏覽器的雲端拼字檢查
  會把欄位內容送到第三方，shadow 不能這樣流出去。

**解析容錯**：去 BOM、CRLF → LF、忽略空行與 `#` 開頭的註解行；NIS 相容行（`+`/`-` 開頭）
略過並警告。欄位數不對的行不會讓整批失敗，而是記為 `parse_error` 並回報「哪個 textbox、第幾行」，
UI 直接標在該 textbox 旁。

**上限**：三個 textbox 合計 ≤ 1 MiB、≤ 20,000 行，超過回 422；preview 端點有 rate limit。

Preview 的 request 與 response：

```
POST /api/v1/teams/{team}/import/preview
{
  "source": "posix",
  "passwd": "root:x:0:0:root:/root:/bin/bash\n...\nbob:x:5002:5002::/home/bob:/bin/zsh\n",
  "shadow": "root:*:20000:0:99999:7:::\n...\ncarol:$6$Xy9...\n",
  "group":  "",
  "target": "user_only"
}

200 OK
{
  "plan_digest": "sha256:9f2c...",
  "items": [
    {"id": "passwd:1", "username": "root",  "uid": 0,
     "classification": "skipped_out_of_range", "selectable": false},
    {"id": "passwd:3", "username": "alice", "uid": 5001,
     "classification": "new", "action": "create",
     "hash": {"scheme": "yescrypt", "locked": false}},
    {"id": "passwd:4", "username": "bob",   "uid": 5002,
     "classification": "conflict", "action": "skip", "options": ["skip", "update_password", "update_all"],
     "hash": {"scheme": null, "locked": true},
     "problems": ["username 已存在（uid 5002）"]}
  ],
  "parse_errors": [
    {"file": "shadow", "line": 5, "reason": "expected 9 fields, got 2"}
  ]
}
```

回應**不回傳 hash 本身**，只回 scheme 與是否鎖定；hash 只留在管理者自己貼上的 textbox 裡。

### 5.2 Preview 分類邏輯

依序處理（三段文字可同時存在，任一可空）：

1. 先解析 group，再 passwd，最後 shadow（hash 依 username 掛回 user）。
   只差在大寫的名稱（`Alyson`）在三個檔裡一律先轉成小寫——username、shadow 的名稱、群組名稱與成員——所以 shadow 與群組成員仍對得到人；home 照 passwd 寫的（`/home/Alyson`），preview 註明改名。
2. **passwd 行**：uid ∉ uid ranges → `skipped_out_of_range`（列出但不可勾）；
   username 已存在 → `conflict`，預設 skip，可改選 `update_password` 或 `update_all`（§5.5）；username 是新的但 uid 被別的 user 佔用 → `conflict`，只能 skip。
3. **group 行**：
   - gid ∈ gid ranges → normal group 候選。
   - gid ∈ uid ranges 且 `name == 某匯入/現存 user 的 username` 且 `gid == 其 uid`
     → 視為該 user 的 **user group**（不另建 group）。行上列的其他成員不匯入（user group 只有 user 自己，v0.32），preview 註明。
   - 其他落在 uid ranges 的 → `skipped_out_of_range`。
4. **user 的 gid**：== 自己 uid ✅；∈ gid ranges 且該 group 本次會存在 ✅；
   否則提供選項：`remap_to_uid`（預設勾選）或 skip 該 user。
5. **shadow**：hash 原樣匯入（`$6$`/`$y$`/`$5$` 接受，`$1$` 警告）；
   空白、`*`、`!`、`!!` 或無 shadow 行 → 沒有密碼（不鎖定）；`!` 加上一個 hash（舊機器上被 `passwd -l` 鎖住）→
   保留 hash、`locked=true`，解鎖就恢復原密碼。欄位 3（lastchg）換算回 `password_changed_at`。
6. members 中不存在於 team 的 username → 該成員個別剔除並警告（不整行作廢）。
7. **匯入目標**：`user_only`（預設）或 `account_and_user`——後者以 username 為 login
   建 Account 並綁定，匯入的 hash 同時作為兩者密碼；login 已存在 → 該列**只建 User**，preview 附上說明，
   需要時到 user 頁手動綁定（名字相同不代表是同一個人，不自動綁定別人的帳號）。對已存在的 user 選覆寫時，匯入目標同樣生效（§5.5）。


### 5.3 Commit

Preview 不落庫，server 也**不暫存**貼上的內容（shadow hash 不進任何 staging 表或 cache）。
commit 時前端把同一份文字連同勾選結果再送一次，server 從頭重算：

```
POST /api/v1/teams/{team}/import/commit
{
  "input": {"source": "posix", "passwd": "...", "shadow": "...", "group": "", "target": "user_only"},
  "plan_digest": "sha256:9f2c...",
  "decisions": [
    {"id": "passwd:3", "action": "create"},
    {"id": "passwd:4", "action": "update_password"}
  ]
}
```

- 按下「預覽」後 textbox 轉唯讀；要改內容得按「修改」回到編輯狀態，preview 隨之清除。
- server 重新解析、重新分類，算出的 `plan_digest` 必須等於 preview 時的值，否則回 409，UI 提示重新預覽。
- `plan_digest = SHA-256(source ‖ 正規化後的貼上文字 ‖ 欄位對應 ‖ target ‖ team.serial)`。納入 `team.serial`：
  preview 之後若有人改了 users / groups / ranges，舊的勾選直接作廢，不會套到過期的分類上。
- item id 是「textbox:行號」，文字不變 id 就不變；不在 `decisions` 裡的 item 一律不動。

Commit 對每個勾選項執行與手動建立完全相同的 service 函式（同一套驗證路徑，不開後門），
全部包在一個 transaction，任一 DB 層不變量爆炸即整批回滾。

稽核：`audit_log` 記一筆 `import.commit`（各 username 與 create / update），
**不記 hash、不記原始文字**；import 端點的 request body 不進 access log。

### 5.4 從試算表貼上

在 Google 試算表選取含標題列的範圍、複製，貼進「試算表」分頁的 textbox。貼上的內容是 TSV
（欄位以 Tab 分隔），第一列必須是標題：

```
Username	Your Name	Your Student ID	Phone number	Line ID	Line Display Name	Facebook ID	Telegram ID	Whatsapp ID	電子郵件地址	Note	時間戳記
alice	王小明	R12922001	0912345678	alice_w	小明		@alicew	無	alice@example.edu	碩二	2023/7/13 下午 1:32:24
bob	陳大文	R12922002	0987654321	bobchen					bob@example.edu		2023/7/14 上午 9:00:00
```

欄位依**標題名稱**對應：不看順序、不分大小寫、忽略前後空白。中文標題（姓名、學號、電話、電子郵件地址、備註）也認得。

| 試算表標題 | 存到 | 說明 |
|---|---|---|
| Username | `users.username` | 必填；需符合 §2.6 的字元集。只差在大寫的（`Alyson`）轉成小寫，home 保留原本的大小寫（`/home/Alyson`）；其他不合的不自動改寫 |
| Your Name | `users.full_name` | 建 Account 時也當 `display_name` |
| Your Student ID | `users.student_id` | |
| Phone number | `users.phone` | |
| Email、電子郵件地址 | `users.email` | |
| Line ID、Line Display Name、Facebook ID、Telegram ID、Whatsapp ID | `users.extra` 的 `line_id`、`line_display_name`、`facebook_id`、`telegram_id`、`whatsapp_id` | user 本人之後可改 |
| Note、VPN | `users.admin_extra` 的 `note`、`vpn` | 只有 team admin 以上看得到、改得了 |
| 時間戳記、Timestamp | `users.admin_extra` 的 `submitted_at` | Google 表單自動加的欄，原字串照存 |
| Expire time、Expire ime、到期日 | `users.admin_extra` 的 `expire_at` | 原字串照存；portal 不會依它停用 user |

- 內容是「無」、「沒有」、「none」、「N/A」、「-」的儲存格當成空白：表單上大家用它表示「沒有」，不該被存成 ID，也不會覆寫現值。
- Email 不是信箱格式、或欄位太長的儲存格，preview 標出來並略過那一格，該列照常匯入。
- 認不得的標題在 preview 列為「未對應」，預設忽略；管理者可逐欄指定存到 `extra` 的某個 key。對應結果以 `columns` 隨 request 送出。
- 試算表沒有密碼。新 user 的 uid 有兩種來源，preview 前選定：
  - **自動配**（預設）：range 內最小可用，preview 就顯示配到的號碼。
  - **取自某一欄**（`uid_column`；舊名冊一直拿 Your Student ID 當 uid）：只收數字，開頭的 0 不算
    （與 `useradd -u` 相同），preview 註明。該欄空白或不是數字的列**不建立**；uid 不在 team 的 uid range 的列歸為 `skipped_out_of_range`、
    已被別的 user / 群組用掉的列歸為 `conflict`，兩者都不可勾。已存在的 user 不因這一欄改 uid，preview 只提示兩者不同。

  gid = uid，home / shell 用 team 預設（上表大寫的例外），沒有密碼（不鎖定），等第二次貼上再設（§5.6）。
- 匯入目標選 `account_and_user` 時，Account 的 login = username、`display_name` = Your Name，
  密碼同樣是空的（無法登入 portal），之後跟著 user 一起設。
- 分類：`new`；`conflict`（username 已存在，§5.5）；`invalid`（username 空白或不合字元集、uid 欄空白或不是數字，不可勾）；
  `duplicate`（見下）。
- 同一個 username（轉小寫後）、或用 uid 欄時同一個 uid 的列**互斥**，item 以 `exclusive_with` 列出彼此。
  第一列照它原本的預設動作，後面的列歸為 `duplicate`、預設 skip，但可以改勾；改勾時 UI 把同組其他列改成 skip，
  commit 時同組勾了兩列回 422。
- 解析：儲存格含 Tab 或換行時 Google 試算表會用雙引號包住，依 TSV 引號規則解開；某列欄位比標題少就補空白，
  比標題多記為 `parse_error`。整份沒有 Tab 但有逗號時當 CSV 解析。
- 電話欄若在試算表裡是數字格式，開頭的 0 會不見（`0912…` 變 `912…`）。preview 對這種值給警告，不自動補。

```
POST /api/v1/teams/{team}/import/preview
{
  "source":  "sheet",
  "sheet":   "Username\tYour Name\t...\nalice\t王小明\t...\n",
  "columns": {"Lab": "extra.lab"},
  "uid_column": "Your Student ID",
  "target":  "account_and_user"
}
```

item id 是 `sheet:列號`（標題列是第 1 列）。上限與 §5.1 相同。

### 5.5 已存在的 user：詢問後覆寫

兩種來源遇到 team 裡已有的 username 都歸為 `conflict`，**預設動作是 skip**，不會默默覆寫。
preview 對每個衝突項附上 `diff`（現值 → 新值；密碼只顯示「會變更」與 scheme），管理者看過再選：

| 來源 | 可選動作 | 覆寫範圍 |
|---|---|---|
| 試算表 | `update` | 表中**非空**的基本資料欄位。空白儲存格不會清掉現值；不動 uid、gid、密碼、docker / sudo 屬性 |
| passwd + shadow | `update_password` | `crypt_hash`、`locked`、`password_changed_at` |
| passwd + shadow | `update_all` | 上一列再加 uid、gid、home、shell；GECOS 只在 `full_name` 空白時填入 |

- UI 可以整批設定（「已存在的全部：略過／只覆寫密碼／全部覆寫」）再逐列調整；送出前跳確認框，列出將被覆寫的 user 數與 diff。
- **匯入目標對覆寫同樣生效**。選 `account_and_user` 時：user 尚未綁定 → 建 Account 並綁定，密碼取 user 覆寫後的 hash；
  已綁定而 Account 還沒有密碼 → 一併設成同一個 hash；已綁定且 Account 已有自己的密碼 → 不動 Account。
- `update_all` 改 uid 時，user group 由 trigger 連動（§7.3 c），但**節點與 NAS 上既有檔案的擁有者不會跟著變**，diff 會標出這一點。
  目標 uid 被不在本批的 user 佔用時，該項只能選 `update_password`。
  commit 先處理 uid 變更（批內互換以 range 內的空號中轉），再建立新 user。
- 稽核：覆寫記下各欄位的舊值與新值，密碼只記「已變更」。

### 5.6 典型流程：先貼試算表，再貼 passwd + shadow

1. **試算表**分頁貼上名單，目標選 `account_and_user` → 建立 Account + User，帶基本資料，尚無密碼。
2. **passwd / shadow** 分頁貼上舊機器的兩個檔案 → 名單上的人全部是 `conflict`，整批選 `update_password`
   （或 `update_all`）→ 密碼寫入 User，也寫入第 1 步建的 Account；舊機器上鎖定的人匯入後維持鎖定。
   passwd 裡有、名單上沒有的人是 `new`，可以不勾。

要注意 uid：第 1 步預設自動配號，不會等於舊機器上的 uid。舊機器的 uid 若本來就是名冊上的某一欄（例如學號），第 1 步選那一欄當 uid 就對得上（§5.4）。
舊機器或 NAS 上已有這些人的檔案時，第 2 步要選 `update_all` 把 uid 改回舊值。
也可以把順序反過來：先貼 passwd + shadow 建 user（uid 直接沿用），再貼試算表以 `update` 補基本資料並建 Account。
結果相同（有測試對兩種順序逐欄比對），而且不必改 uid。

改 uid 時，目標 uid 若屬於另一個 user，那個人必須在同一批也選 `update_all` 一起搬走，否則 commit 回 422 並說明是誰擋住。

---

## 6. Linux 客戶端

### 6.1 設定

```toml
# /etc/account-agent/config.toml
server = "https://portal.example.edu"
token_file = "/etc/account-agent/token"     # 0600 root
# ca_file = "/etc/account-agent/ca.pem"    # portal 的憑證不是公開 CA 簽發時才需要
authorized_keys_mode = "central"            # central | home
min_users_guard = 1        # 快照 user 數低於此值時拒絕套用（防 server 端誤清空）

[host_groups]              # 屬性 → 本機群組候選，取第一個存在的（§6.3）
docker = ["docker"]
sudo   = ["sudo", "wheel"] # Ubuntu 是 sudo，Fedora 是 wheel；這台不接受 sudo 屬性就設成 []

[storage]                  # NAS 上的存放區（§10.4、§10.7）
provision = false          # true：透過這台的 NFS 掛載建立、修正、封存目錄（jobs 那台）；運算節點只使用，維持 false
kmod = "auto"              # auto | required | off：把存放區清單交給 portal_nfs
```

systemd service + timer（如每 2 分鐘，帶 jitter），也可 `account-agent sync --dry-run` 手動跑。

**安裝**（v0.12）：portal 的「機器 token」頁給一行指令，在 Ubuntu 22.04 / 24.04（x86_64）節點上以 root 執行。
用位址開 portal 時，憑證來自 portal 自己的 CA（`deploy/make-ip-cert.sh`，nginx 設定見 `deploy/nginx-account-portal.conf`），指令先下載 CA、比對頁面上顯示的 sha256，之後只信任這個 CA；用名稱開時憑證來自公開的 CA，指令不帶 CA（v0.30）：

```
curl -fsSk https://portal/install/files/ca.pem -o /tmp/portal-ca.pem \
  && echo "<sha256>  /tmp/portal-ca.pem" | sha256sum -c \
  && curl -fsS --cacert /tmp/portal-ca.pem https://portal/install/node.sh \
     | sudo bash -s -- --server https://portal --ca /tmp/portal-ca.pem
```

腳本（`deploy/install-node.sh`）在終端機上詢問 token（不進 shell 歷史），安裝靜態的 `portal-agent`、寫設定檔、
讓 sshd 讀 `/etc/ssh/authorized_keys.d/%u`、以 DKMS 編譯並載入 `portal_nfs`（用核心自己的編譯器版本），
先 `--dry-run` 給人確認，再啟用 timer。每個下載都對 `/install/SHA256SUMS` 檢查。再跑一次就是升級，設定檔與 token 保留。
選項：`--no-kmod`、`--provision`、`--token-file`、`--yes`。

`--jobs`（v0.14）給 portal 自己那台，或任何一台掛著 NAS、保留 root 的機器：不同步帳號、不設定 sshd、不裝核心模組，
只安裝並啟動 `account-agent-jobs.service`（`portal-agent jobs`），負責 NAS 上的工作（§10.8），包含自己掛載 portal 列出的掛載點（沒有 `mount.nfs` 時腳本會裝 `nfs-common`）。任何發行版都可以。裝在 portal 自己那台時，token 可以不經網頁，直接在本機簽發：`portal-server token <team id> <名稱>`（印出一次；稽核紀錄裡沒有帳號）。

portal 提供的路徑都不需登入：`/install/node.sh`、systemd 單元、`/install/SHA256SUMS`、`/install/files/{portal-agent,portal_nfs.tar.gz,ca.pem}`。
後三個檔案放在 `PORTAL_DOWNLOADS`（預設 `/usr/local/share/account-portal`），由 `deploy/build-downloads.sh` 產生，
server 升級不必重編 agent。

### 6.2 同步演算法（範圍內合併，非整檔覆蓋）

```
1. GET snapshot（帶 If-None-Match）；304 → 結束。
   先看本機檔案裡 agent 自己那幾行的指紋是否與上次相同；被改過就不帶 If-None-Match，重新套用。
2. 管理集合 M = uid_ranges ∪ gid_ranges ∪ state.last_ranges
   （state 記上次套用的 ranges：range 縮小後，掉出範圍的舊條目仍要清掉，
    否則變成無人管理的殭屍帳號）。
3. passwd/shadow：保留本機所有 uid ∉ M 的行 → 追加快照內全部 user
   （home/shell 為 null 者用 team 預設展開；locked 者 shadow hash 前綴 "!"，到期日設為 1，連 ssh key 與 cron 一併擋下）。
   group 同理：保留 gid ∉ M 的行 → 追加快照 groups（user group + normal group）。
4. 防呆：絕不動 uid/gid < 1000 的行（唯一例外是 §6.3 的群組成員欄）（server 端 range 下限已擋，客戶端再擋一次）；
   套用前跑內建一致性檢查（重覆 uid、非法字元），失敗即中止不寫。
   快照裡的名稱與範圍外的本機帳號或群組同名時也中止：那一行不歸 agent 管，只能請人處理。
5. 原子寫入：同目錄 tempfile → fsync → rename，過程持有 /etc/.pwd.lock（passwd、useradd 用的同一把鎖）；
   保留 .bak；各檔沿用原本的擁有者與權限（Debian / Ubuntu 的 shadow 是 root:shadow 0640）。
6. authorized_keys：
   - central 模式（建議）：寫 /etc/ssh/authorized_keys.d/<username>（root 擁有），
     sshd_config 設 AuthorizedKeysFile /etc/ssh/authorized_keys.d/%u —— 使用者弄壞不了，
     agent 也不必碰 home。
   - home 模式：寫 ~user/.ssh/authorized_keys（處理 chown/0600，home 不存在則跳過）。
   - locked 的 user 兩種模式都不發 key。
7. 寫回 state（serial、本次 ranges、agent 那幾行的指紋）。
```

刪除語意自動成立：user 在 server 端被刪 → 不在快照裡但 uid ∈ M → 合併時自然消失。

**變動一秒內到節點（v0.21）**：節點不再只靠 timer 輪詢。

- 同步端點的 ETag 改成內容的雜湊（不含 serial），不是 team serial：team 裡別的東西變了（例如有人改密碼），存放區清單的 ETag 不變，節點不會白抓一次。帳號和存放區清單各有各的 ETag。
- **長輪詢**：`GET /sync/v1/snapshot?wait=N`、`/sync/v1/nodes?wait=N` 帶 `If-None-Match`，內容沒變就先不回，等到有變動或 N 秒（最多 30）後才回 304。伺服器在每個真的改了東西的寫入交易之後喚醒等待者；找不到東西的請求不寫入，不會互相吵醒。
- `GET /sync/v1/watch?accounts=<tag>&nodes=<tag>&wait=25`：一條連線同時等兩份，任一份不同就回兩個新的 tag，否則 304。
- `portal-agent follow`（`account-agent-follow.service`）掛著 watch，一有變動就跑一次 sync；`account-agent.timer` 改成每 15 分鐘一次當保險（例如核心模組重載後把清單放回去）。兩者用 state 目錄裡的檔案鎖排隊，不會同時跑；後到的等前一個跑完。
- 工作程式領工作（`POST /sync/v1/jobs/claim?wait=25`）也一樣：一排進去就開始。

### 6.3 主機群組：docker 與 sudo

快照裡每個 user 帶 `host_groups`（§2.8）。agent 寫完 passwd / group 之後處理：

1. 對設定檔 `[host_groups]` 的每個屬性，依序找候選名稱中**第一個存在於本機 `/etc/group` 的群組**。
   都不存在（例如這台沒裝 Docker）→ 略過並記 log，**不建群組**。
2. 應有成員 = 快照中帶該屬性的 username。新的成員欄 =（原成員 − agent 上次加進去的人）∪ 應有成員。
3. 只改該行的成員欄，群組名稱、gid、密碼欄不動；`/etc/gshadow` 有對應行時同步成員欄。
   這是「不動 gid < 1000 的行」的唯一例外。
4. agent 把「自己加過誰」記在 state。管理員手動加進群組的本機帳號不在這份紀錄裡，永遠不會被移除；
   取消屬性或刪除 user 後，下一輪同步就把那個人拿掉。
5. 候選清單設成 `[]` 的屬性，agent 不處理，並把先前加過的人移除。

群組成員在登入時才生效：新增要重新登入，移除不影響已開啟的 session。容器不同：群組變動會重啟運行中的容器（v0.38，§2.9、§11.3）。
agent 不寫 sudoers；`sudo` 屬性靠發行版預設的 `%sudo` / `%wheel` 規則生效，sudo 時輸入的是 user 自己的密碼。

### 6.4 新使用者的 home

建立 user 時（手動、註冊通過或匯入都一樣），由執行 `portal-agent jobs` 的那台機器在 NAS 上建立他的 home。位置是 team 的設定，程式不知道任何 dataset 的名稱。

- **team 設定**：`home_nfs`（例如 `10.0.0.7:/pool/Home`）是 Home 目錄樣式在 `{username}` 之前的部分（例如 `/home/`）在 NAS 上對應的資料夾；留空就不建立。`home_skel` 是模板，那台機器上的資料夾，預設 `/etc/skel`，留空只建空的 home。`home_mode` 是權限，預設 0750。team admin 可以改。
- **哪個資料夾**：user 自己的 home（有設定的話）或 team 的樣式，去掉前面那段之後剩下的名稱；例如 home 是 `/home/Jeff0102030433` 就建 `Jeff0102030433`。home 不在那個目錄底下的 user 不建。
- **怎麼建**：資料庫在 user 建立時把他標成「等待建立」（只有 team 有設定 `home_nfs` 時）。工作程式用長輪詢拿到清單：資料夾已經存在就**完全不動**，回報「已存在」；不存在才建立。建立時先是 root 的、0700，把模板的檔案與資料夾複製進去（連結不複製），最後交給 user（uid:gid）並設成 team 的權限。
- **NAS 沒掛上時**不回報，稍後再試；其他錯誤回報「建立失敗」與原因，顯示在 user 頁。
- **既有的 user 不會自動補建**，避免和搬家撞在一起（例如替還沒搬過來的人先建一個空的 home）。team admin 可以在 user 頁按「建立 home」個別要求，同樣只在不存在時才建。

```
GET  /sync/v1/homes?wait=25                       # 工作程式：{nfs_host, nfs_path, skel, mode, homes: [{user_id, username, dir, uid, gid}]}
POST /sync/v1/homes/{user}                        # {ok, existed?, message?}
POST /teams/{t}/users/{u}/home                    # team admin：再要求一次（不存在才建）
PATCH /teams/{t}                                  # {home_nfs?, home_skel?, home_mode?}
```

---

## 7. 資料庫：SQLite（結論與用法）

### 7.1 選型結論

| 選項 | 評估 |
|---|---|
| **SQLite（原生，建議）** | 單一寫入者、admin 操作為主的低寫入量、機器輪詢又被 ETag 消掉——就是 SQLite 的教科書場景。零維運、單檔備份、trigger/FK/STRICT 足以承載全部連動邏輯 |
| Turso / libSQL | 價值在託管與 embedded replica（多地讀），本系統只有一台 server，徒增網路依賴與 auth 複雜度。日後真要多點讀取再遷移，SQL 相容成本低 |
| Limbo（Turso 的 Rust 重寫） | 仍 beta，trigger 等特性未完備，**帳號系統不要當白老鼠** |

啟用：`PRAGMA foreign_keys=ON`（每連線）、`journal_mode=WAL`、`synchronous=NORMAL`、
`busy_timeout=5000`；全表 `STRICT`；寫入用 `BEGIN IMMEDIATE`。
備份：cron `VACUUM INTO`（每日）＋可選 Litestream 連續複寫到 S3/MinIO。

### 7.2 Schema（節錄核心）

```sql
CREATE TABLE orgs (
  id   INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE teams (
  id            INTEGER PRIMARY KEY,
  org_id        INTEGER NOT NULL REFERENCES orgs(id) ON DELETE RESTRICT,
  name          TEXT NOT NULL,
  serial        INTEGER NOT NULL DEFAULT 0,
  home_pattern  TEXT NOT NULL DEFAULT '/home/{username}',
  default_shell TEXT NOT NULL DEFAULT '/bin/bash',
  registration_mode TEXT NOT NULL DEFAULT 'closed'
                    CHECK (registration_mode IN ('closed','approval','open')),
  registration_code TEXT,                  -- 邀請碼，非 NULL 時申請必填
  UNIQUE (org_id, name)
) STRICT;

CREATE TABLE team_ranges (
  id      INTEGER PRIMARY KEY,
  team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  kind    TEXT NOT NULL CHECK (kind IN ('uid','gid')),
  lo      INTEGER NOT NULL CHECK (lo >= 1000),
  hi      INTEGER NOT NULL,
  CHECK (lo <= hi)
) STRICT;

CREATE TABLE accounts (
  id              INTEGER PRIMARY KEY,
  login           TEXT NOT NULL UNIQUE,
  password_hash   TEXT NOT NULL,            -- crypt(3) 格式，系統生成 = yescrypt（§8）
  display_name    TEXT NOT NULL DEFAULT '',
  is_system_admin INTEGER NOT NULL DEFAULT 0 CHECK (is_system_admin IN (0,1))
) STRICT;

CREATE TABLE org_admins  (org_id  INTEGER NOT NULL REFERENCES orgs(id)  ON DELETE CASCADE,
                          account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                          PRIMARY KEY (org_id, account_id)) STRICT;
CREATE TABLE team_admins (team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                          account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                          PRIMARY KEY (team_id, account_id)) STRICT;

CREATE TABLE registration_requests (
  id         INTEGER PRIMARY KEY,
  team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  username   TEXT NOT NULL,
  detail     TEXT NOT NULL DEFAULT '{}',    -- 申請時填的基本資料
  status     TEXT NOT NULL DEFAULT 'pending'
             CHECK (status IN ('pending','approved','rejected')),
  decided_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  decided_at INTEGER,
  created_at INTEGER NOT NULL
) STRICT;
-- 同一 account 對同一 team 僅一筆 pending
CREATE UNIQUE INDEX reg_one_pending
  ON registration_requests (team_id, account_id) WHERE status = 'pending';

CREATE TABLE users (
  id         INTEGER PRIMARY KEY,
  team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  account_id INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  username   TEXT NOT NULL,
  uid        INTEGER NOT NULL,
  gid        INTEGER NOT NULL,
  crypt_hash TEXT NOT NULL DEFAULT '!',     -- crypt(3) 格式，機器登入用
  locked     INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0,1)),
  home       TEXT,                          -- NULL → team.home_pattern
  shell      TEXT,                          -- NULL → team.default_shell
  password_changed_at INTEGER,
  full_name  TEXT NOT NULL DEFAULT '',
  student_id TEXT NOT NULL DEFAULT '',
  email      TEXT NOT NULL DEFAULT '',
  phone      TEXT NOT NULL DEFAULT '',
  extra      TEXT NOT NULL DEFAULT '{}',    -- JSON
  admin_extra TEXT NOT NULL DEFAULT '{}',   -- JSON：note、vpn …，admin 專用（§2.6）
  UNIQUE (team_id, username),
  UNIQUE (team_id, uid)
) STRICT;

CREATE TABLE groups (
  id            INTEGER PRIMARY KEY,
  team_id       INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  name          TEXT NOT NULL,
  gid           INTEGER NOT NULL,
  kind          TEXT NOT NULL CHECK (kind IN ('normal','user')),
  user_id       INTEGER REFERENCES users(id) ON DELETE CASCADE,   -- kind='user' 專用
  owner_user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,  -- normal group owner
  -- team-everyone 也是 'normal'，由 teams.everyone_group_id 標出（不變量 10）
  UNIQUE (team_id, name),
  UNIQUE (team_id, gid),
  CHECK ((kind = 'user') = (user_id IS NOT NULL))
) STRICT;

CREATE TABLE group_members (
  group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
  user_id  INTEGER NOT NULL REFERENCES users(id)  ON DELETE CASCADE,
  PRIMARY KEY (group_id, user_id)
) STRICT;
-- group_admins 同構
-- group_parents、group_below、group_members_all：子群組（v0.42），見 §2.12

CREATE TABLE ssh_keys (
  id      INTEGER PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  key     TEXT NOT NULL,
  comment TEXT NOT NULL DEFAULT ''
) STRICT;

CREATE TABLE user_host_groups (            -- docker / sudo 屬性（§2.8）
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  key     TEXT NOT NULL CHECK (key IN ('docker','sudo')),
  PRIMARY KEY (user_id, key)
) STRICT;

CREATE TABLE resources (
  id       INTEGER PRIMARY KEY,
  name     TEXT NOT NULL,
  kind     TEXT NOT NULL DEFAULT 'generic' CHECK (kind IN ('generic','storage')),  -- 未來加 'gpu'（§10）
  org_id   INTEGER REFERENCES orgs(id)   ON DELETE SET NULL,
  team_id  INTEGER REFERENCES teams(id)  ON DELETE SET NULL,
  group_id INTEGER REFERENCES groups(id) ON DELETE SET NULL,
  meta     TEXT NOT NULL DEFAULT '{}'
) STRICT;

CREATE TABLE machine_tokens (
  id           INTEGER PRIMARY KEY,
  team_id      INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  name         TEXT NOT NULL,
  token_hash   BLOB NOT NULL UNIQUE,       -- SHA-256(token)
  last_used_at INTEGER,
  revoked_at   INTEGER
) STRICT;

CREATE TABLE audit_log (
  id         INTEGER PRIMARY KEY,
  at         INTEGER NOT NULL,
  account_id INTEGER,
  action     TEXT NOT NULL,
  target     TEXT NOT NULL,
  detail     TEXT NOT NULL DEFAULT '{}'
) STRICT;
```

### 7.3 Trigger：讓 DB 自動處理連動（你提的 user group 連動就在這）

CHECK 不能含子查詢，跨表不變量一律用 trigger `RAISE(ABORT, ...)`：

```sql
-- (a) uid 必須落在 team 的 uid ranges 內（groups 的 gid 檢查同構）
CREATE TRIGGER users_uid_in_range
BEFORE INSERT ON users BEGIN
  SELECT RAISE(ABORT, 'uid out of managed_uid_range')
  WHERE NOT EXISTS (SELECT 1 FROM team_ranges
                    WHERE team_id = NEW.team_id AND kind = 'uid'
                      AND NEW.uid BETWEEN lo AND hi);
  -- gid：等於自己的 uid，或同 team 某 normal group 的 gid
  SELECT RAISE(ABORT, 'invalid primary gid')
  WHERE NEW.gid <> NEW.uid
    AND NOT EXISTS (SELECT 1 FROM groups
                    WHERE team_id = NEW.team_id AND gid = NEW.gid
                      AND kind = 'normal');
END;   -- BEFORE UPDATE OF uid, gid 版本同構，但放行「gid 仍等於舊 uid」的過渡狀態：
      -- 改 uid 時 trigger (c) 緊接著會把 gid 帶到新 uid

-- (b) 建 user 自動建 user group（連動核心）
CREATE TRIGGER users_create_user_group
AFTER INSERT ON users BEGIN
  INSERT INTO groups (team_id, name, gid, kind, user_id, owner_user_id)
  VALUES (NEW.team_id, NEW.username, NEW.uid, 'user', NEW.id, NEW.id);
END;

-- (c) username / uid 變更 → user group 連動改名改號；原 gid==舊 uid 的一併跟上
CREATE TRIGGER users_sync_user_group
AFTER UPDATE OF username, uid ON users BEGIN
  UPDATE groups SET name = NEW.username, gid = NEW.uid WHERE user_id = NEW.id;
  UPDATE users  SET gid = NEW.uid
   WHERE id = NEW.id AND gid = OLD.uid AND NEW.uid <> OLD.uid;
END;

-- (d) user 還活著就不准動它的 user group；user 刪除的 CASCADE 則放行
--     （CASCADE 執行時父列已先移除，EXISTS 為假 → 通過。以整合測試釘死此行為）
--     刪 team 的 CASCADE 可能先刪到 groups，這時 user 還在，所以 team 已不存在時也放行
CREATE TRIGGER user_group_no_delete
BEFORE DELETE ON groups
WHEN OLD.kind = 'user'
 AND EXISTS (SELECT 1 FROM users WHERE id = OLD.user_id)
 AND EXISTS (SELECT 1 FROM teams WHERE id = OLD.team_id) BEGIN
  SELECT RAISE(ABORT, 'user group lifecycle is bound to its user');
END;

--     user 還在時不可變，唯一例外是 gid 跟著 user 的 uid 走（trigger c）。
--     刪 user 時 owner 會先被 SET NULL 再 CASCADE 刪除，此時父列已不存在 → 放行
CREATE TRIGGER user_group_immutable
BEFORE UPDATE OF gid, kind, user_id, owner_user_id ON groups
WHEN OLD.kind = 'user'
 AND EXISTS (SELECT 1 FROM users WHERE id = OLD.user_id)
 AND (NEW.kind <> 'user'
      OR NEW.user_id IS NOT OLD.user_id
      OR NEW.owner_user_id IS NOT OLD.owner_user_id
      OR NEW.gid <> (SELECT uid FROM users WHERE id = OLD.user_id)) BEGIN
  SELECT RAISE(ABORT, 'user group is immutable');
END;

-- (e) range 兩兩不相交（不分 kind），縮小時不得遺留現存 uid/gid
CREATE TRIGGER ranges_no_overlap
BEFORE INSERT ON team_ranges BEGIN
  SELECT RAISE(ABORT, 'ranges overlap')
  WHERE EXISTS (SELECT 1 FROM team_ranges
                WHERE team_id = NEW.team_id
                  AND NOT (hi < NEW.lo OR lo > NEW.hi));
END;

-- (f) group 成員必須同 team
CREATE TRIGGER members_same_team
BEFORE INSERT ON group_members BEGIN
  SELECT RAISE(ABORT, 'member must be in the same team')
  WHERE (SELECT team_id FROM groups WHERE id = NEW.group_id)
     <> (SELECT team_id FROM users  WHERE id = NEW.user_id);
END;

-- (g) resource 範圍鏈（不能跨）
CREATE TRIGGER resources_scope_chain
BEFORE UPDATE OF org_id, team_id, group_id ON resources BEGIN
  SELECT RAISE(ABORT, 'group not in resource team')
  WHERE NEW.group_id IS NOT NULL
    AND (SELECT team_id FROM groups WHERE id = NEW.group_id)
        IS NOT NEW.team_id;
  SELECT RAISE(ABORT, 'team not in resource org')
  WHERE NEW.team_id IS NOT NULL
    AND (SELECT org_id FROM teams WHERE id = NEW.team_id)
        IS NOT NEW.org_id;
END;   -- BEFORE INSERT 同構。UPDATE 版另外放行一個過渡狀態：刪 team 時 team_id 先被 SET NULL、
      -- group_id 稍後才隨 group 清掉；這時 group 所屬的 team 已不存在

-- (g2) team-everyone（v0.31，不變量 10）：指定時與新建 user 時加入成員，user 還在 team 就不能移出
CREATE TRIGGER teams_everyone_members AFTER UPDATE OF everyone_group_id ON teams
WHEN NEW.everyone_group_id IS NOT NULL BEGIN
  INSERT OR IGNORE INTO group_members (group_id, user_id)
  SELECT NEW.everyone_group_id, id FROM users WHERE team_id = NEW.id;
END;   -- users_join_everyone（AFTER INSERT ON users）同構；teams_everyone_group 檢查是同 team、沒有 owner 與 admin 的 normal group
CREATE TRIGGER everyone_members_stay BEFORE DELETE ON group_members
WHEN EXISTS (SELECT 1 FROM groups WHERE id = OLD.group_id)          -- 刪 group 的 CASCADE 放行
 AND EXISTS (SELECT 1 FROM teams t JOIN users u ON u.team_id = t.id  -- 刪 user、刪 team 的 CASCADE 放行
              WHERE t.everyone_group_id = OLD.group_id AND u.id = OLD.user_id) BEGIN
  SELECT RAISE(ABORT, 'everybody of the team is in team-everyone');
END;
-- (g3) 特殊 group（v0.32，不變量 4、10）：
--   teams_everyone_fixed       指定後不能改、不能取消
--   everyone_group_no_delete   team 還在就不能刪（刪 team 的 CASCADE 放行）
--   everyone_group_immutable   不能改名、改 kind、設 owner
--   special_groups_no_admins   user group 與 team-everyone 不能加 admin
--   user_group_no_members      user group 不能加成員

-- (h) serial 遞增（users/groups/group_members/ssh_keys/user_host_groups/team_ranges 的 I/U/D 各一，形如）
CREATE TRIGGER users_bump_serial
AFTER INSERT ON users BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id;
END;
```

分工原則：**app service 層是唯一寫入路徑**（好報錯、好測試、能寫 audit log），
trigger 是保底防線——任何 bug 或手滑的 SQL 都撞不破不變量。
「刪 normal group 時有 user 以其為 primary gid 則拒絕」這類需要 force 分支的邏輯放 app 層。

---

## 8. 安全性

- 全站 TLS（快照含 shadow hash）；HSTS。
- 密碼一律 crypt(3) 格式，**系統生成（註冊、改密碼、admin 重設）= yescrypt `$y$`**，
  Account 與 User 同一套。驗證／匯入認得 `$y$`/`$6$`/`$5$`（`$1$` 匯入警告、登入拒絕）；
  Account 以舊格式 hash 登入成功後透明 rehash 升級成 `$y$`
  （User 的 hash 拿不到明文，於下次改密碼時升級）。
- `$y$` 相容性：需 libxcrypt（Debian 11+ / Ubuntu 20.04+ / RHEL 9 / Fedora / Arch 皆可）；
  CentOS 7、Alpine（musl）的 crypt 不認得 `$y$`——這類舊機器密碼登入會失效
  （ssh key 不受影響），必要時見 §12 的降級開關。
- 登入與改密碼 rate limit；改密碼要求舊密碼；admin 重設走另一權限。
- Machine token 僅存 hash、可撤銷、稽核 last_used；一台機器一枚 token。
- 所有寫入記 `audit_log`（誰、何時、對誰、做了什麼）。
- 匯出欄位字元集白名單（見 §2.6，防 passwd/group 行注入）。
- 匯入貼上的 shadow 文字只存在於該次 request：不暫存、不寫 log、audit 不記 hash，preview 回應也不回傳 hash；textbox 關閉 spellcheck／autocomplete（§5.1、§5.3）。
- `docker` / `sudo` 屬性等同節點的 root：只有 team admin 以上能設、變更記 audit、匯入與自助註冊設不了，節點可在 agent 設定拒收（§2.8、§6.3）。代價要講清楚：portal 一旦被攻破，接受這些屬性的節點等於交出 root。
- 客戶端以 root 執行：JSON 嚴格解析、絕不觸碰 uid/gid < 1000（§6.3 的成員欄除外）、min_users_guard 防誤清空。
- **信任的網路**（v0.30）：環境變數 `PORTAL_TRUSTED_NETWORKS`（逗號分隔的 CIDR，例：`10.0.0.0/8,192.168.0.0/16`）。
  設了以後，只有這些網路與本機（loopback）能登入、用 API、跑 Sync API；其他位址只拿得到網頁本身
  （`/`、`/assets/app.js`、`/assets/app.css`）與註冊表單（`GET`/`POST /api/v1/register/{team}`），
  其餘一律 403 `{"outside": true}`，網頁據此顯示「請從內網登入」。從外面送出的註冊不登入、不用帶來的 session（§2.7）。
  沒設就是每個位址都信任（原本的行為）。
  - 用環境變數而不是網頁上的設定：設錯也不會把管理者鎖在網頁外面；改了要重啟 server，啟動時會把生效的網路寫進 log。
  - 判斷用的來源位址就是 rate limit 用的那個：`PORTAL_TRUST_PROXY=1` 時取 `X-Forwarded-For` **最右邊**一筆，也就是我們自己的 proxy 看到的位址；
    client 自己在前面填的不算。所以 `PORTAL_LISTEN` 只能讓 proxy 連得到（`127.0.0.1`），否則啟動時警告：直接連進來的人可以冒充內網位址。
  - nginx 把 `X-Forwarded-For` 設成它看到的位址（`$remote_addr`），不接 client 送來的。
    nginx 前面若還有一層（例：對外的反向代理），nginx 看到的是那一層的位址，外面的人全都會被當成內網；
    這時要用 realip 模組（`set_real_ip_from` 那一層、`real_ip_header X-Forwarded-For`）先把真正的來源放進 `$remote_addr`。
    NAT 轉進來的連線若被改成閘道的位址（SNAT），也是同一個問題。
  - 機器（Sync API）也要在信任的網路裡。
- **Passkey 登入**（v0.35，WebAuthn）：用手機或電腦的指紋、臉部辨識、螢幕鎖或安全金鑰登入 portal，不用輸入密碼。只是 portal 的登入；節點的 ssh 仍用密碼或公鑰，所以密碼照樣要有。
  - **在哪裡用**：環境變數 `PORTAL_PASSKEY_ORIGINS`（逗號分隔，portal 的每個網址，例：`https://portal.example.edu,https://portal-in.example.edu`）；沒設就沒有 passkey。passkey 綁在 `PORTAL_PASSKEY_RP_ID`（預設是這些網址共同的網域，例：`example.edu`），所以在任一個網址建立的都能在另一個用。驗證時只認列出的網址：同一個網域底下的其他網站拿不到可以登入 portal 的簽章。要 https 與網域名稱（`http://localhost` 除外），用 IP 位址開的網頁不能用。
  - **建立**：登入後在「個人設定」，**先再輸入一次密碼**（光有 session 不能多開一個門；錯的次數照改密碼的限制），瀏覽器再請使用者驗證、建立可探索的 passkey（resident key，必須驗證使用者）。不要求 attestation（`none`），只存公鑰（COSE_Key）、演算法（ES256、EdDSA、RS256）、計數器、名稱、是否同步到雲端；每個帳號最多 20 把。帳號有一個隨機的 user handle（`accounts.webauthn_id`），不含任何個人資料。
  - **登入**：登入頁有「用 passkey 登入」，瀏覽器支援時帳號欄的自動填入也會列出 passkey。和密碼登入一樣只能從信任的網路、照位址 rate limit，成功後是同一種 session。server 檢查：challenge 是自己發的、沒用過、5 分鐘內（`webauthn_challenges`，用一次就刪）；網址在名單上；`rpIdHash`；使用者在場且已驗證；簽章；計數器（不是 0 時要往前，倒退表示金鑰被複製，拒絕）；user handle 對得上。任何一項不對都是同一個 401。
  - **管理**：自己的 passkey 可以改名、移除。system admin 重設密碼時可以「也移除他的 passkey」（預設勾選）：帳號可能被別人用過時，別人加的 passkey 不會留下來。刪帳號一併刪除。
  - 簽章用 ring 驗證（`portal-server` 的 `passkey`，在 `SignatureVerifier` 後面，和密碼雜湊一樣）；CBOR、COSE、authenticator data 與各項檢查在 `portal-core` 的 `webauthn`。

---

## 9. 程式架構（OOP）與技術選型

### 9.1 Workspace 佈局與依賴方向

```
portal/
├── portal-types/    # wire 型別：snapshot JSON、API DTO（serde；server/agent 共用）
├── portal-core/     # 領域層：value objects、entities、services、ports —— 零 IO、零 SQL
├── portal-server/   # adapters：axum handlers、SQLite repos、session、static assets
├── portal-agent/    # Linux 客戶端（只依賴 portal-types）
└── portal-nasd/     # NAS daemon，Linux / FreeBSD（只依賴 portal-types，§10.4）
```

依賴單向：`server → core → types`、`agent → types`。
core 不認識 axum 與 rusqlite，一切 IO 以 trait（port）反轉——
整個領域邏輯（含註冊審核、匯入、權限矩陣）用 in-memory 假 repo 就能單元測試。

### 9.2 領域層設計

**Value objects（`core::vo`）——「建構即驗證」，非法值造不出來：**

```
Username / GroupName    字元集驗證（§2.6 的 regex 唯一居所）
Uid / Gid               newtype(u32)
IdRange { lo, hi }      contains() / overlaps()
RangeSet                多段 range 的集合運算（§2.3 全部規則住這裡）
CryptHash               解析 $y$/$6$/$5$/$1$ 與鎖定形式；scheme() / is_locked()
HashScheme              Yescrypt | Sha512 | Sha256 | Md5Legacy
```

**Entities（`core::entity`）：**

```
Org / Team / Account / User / SshKey / Resource /
MachineToken / RegistrationRequest
enum HostGroup { Docker, Sudo }          // §2.8；User.host_groups: Set<HostGroup>

Group { id, team_id, name, gid, kind: GroupKind }
enum GroupKind {
    User   { user_id: UserId },          // gid==uid、不可刪、owner 固定
    Normal { owner: Option<UserId> },
}
```

user group 用 sum type 而非繼承：兩者的差異是「規則」不是「多型行為」，
`match kind` 讓每條規則有唯一居所，「改 user group 的 owner」這種操作在型別上就寫不出來。
`RegistrationRequest.status` 同理：`Pending | Approved { user_id } | Rejected { reason }`。

**密碼（`core::password`）：**

```
trait PasswordHasher   { fn hash(&self, plain: &str) -> CryptHash }
trait PasswordVerifier { fn verify(&self, hash: &CryptHash, plain: &str) -> VerifyResult }

YescryptHasher      // 唯一的生成實作（Account 與 User 共用）
CryptVerifier       // 多格式驗證：$y$ / $6$ / $5$ / $1$

PasswordPolicy {
    hasher:          YescryptHasher,
    login_accepts:   [$y$, $6$, $5$],       // $1$ 登入拒絕
    import_accepts:  [$y$, $6$, $5$, $1$],  // $1$ 匯入警告
    rehash_on_login: true,                  // 舊格式登入成功 → 透明升級 $y$
}
```

實作建議：FFI 綁 libxcrypt 的 `crypt_r`（server 反正跑 Linux，所有格式一次到位）；
純 Rust 的 yescrypt crate 存在但成熟度先驗證再信。trait 隔離讓這個選擇可事後替換。

**權限（`core::authz`）——唯一判定點：**

```
Actor { account_id, is_system_admin,
        org_admin_of: Set<OrgId>, team_admin_of: Set<TeamId>,
        posix_users: Vec<(TeamId, UserId)> }

enum Action { CreateTeam{org}, SetRanges{team}, CreateUser{team},
              DecideRegistration{team}, SetHostGroups{team}, EditMembers{group},
              EditGroupAdmins{group}, ChangeOwnPassword{user}, … }

fn authorize(actor: &Actor, action: Action) -> Result<(), Forbidden>
```

§3 的權限矩陣＝這個函式的 match 表，一格對一個 arm，直接寫表格驅動測試。
handler 一律先組 Actor 再呼叫 service；service 進門第一行就是 `authorize`。

**Ports（`core::ports`，trait；SQLite 實作在 server）：**

```
OrgRepo / TeamRepo / UserRepo / GroupRepo / AccountRepo /
RegistrationRepo / TokenRepo / AuditSink
Tx      // unit of work：一個 use case = 一個 transaction
```

**Services（`core::service`）——唯一寫入路徑：**

```
AuthService          login（CryptVerifier 多格式 + rehash_on_login）、session
RegistrationService  apply / approve / reject（§2.7）
OrgService / TeamService（含 ranges；改 range 走 RangeSet 驗證）
UserService          create（UidAllocator 配號）/ update / delete /
                     reset_password / bind_account / set_host_groups
GroupService         CRUD、members / admins / owner（規則 match 在 GroupKind 上）
SelfService          改密碼 / ssh keys / metadata 白名單
ImportService        preview(input) → ImportPlan／commit(input, digest, decisions)：
                     commit 重新 plan 並比對 digest（§5.3）
SyncService          組 snapshot、serial / ETag
TokenService         簽發（明文一次）/ 撤銷 / 驗證
```

**匯入（`core::import`，純函式無 IO）：**

```
enum ImportInput {                      // portal-types DTO，就是匯入頁的兩個分頁
    Posix { passwd, shadow, group: String, target },
    Sheet { sheet: String, columns: ColumnMap, target },
}
PasswdFile / ShadowFile / GroupFile     // 逐行解析器（容錯、行號回報）
SheetFile                               // TSV / CSV 解析，標題列 → ColumnMap（§5.4）
ImportPlan { digest, items: Vec<ImportItem>, parse_errors }   // 就是 preview 的回傳值
ImportItem { id: ItemRef, source, classification, chosen_action: ItemAction,
             diff: Vec<FieldDiff>, problems }
enum ItemAction { Create, Skip, Update, UpdatePassword, UpdateAll }   // §5.5
ItemRef { file: SourceFile, line: u32 }          // 序列化為 "passwd:3"、"sheet:2"
enum ImportTarget { UserOnly, AccountAndUser }   // §5 的匯入目標

fn plan(input: &ImportInput, team: &TeamView) -> ImportPlan
    // preview 與 commit 共用同一個函式，兩邊的分類結果不可能不一致
```

### 9.3 分層原則

- **Handler 極薄**：parse DTO → 組 Actor → 呼叫 service；`DomainError` enum 對
  HTTP status 的映射只寫一次。
- **ImportService::commit 逐項呼叫 UserService / GroupService 的同一批方法**——
  §5「批量與手動同一條驗證路徑」的承諾直接由呼叫圖保證。
- **RegistrationService 不自己建 user**：approve = authorize + `UserService::create`
  （bind account）+ 複製 Account hash 為 User 初始 hash + 標記 request——
  沒有第二條建帳號的路。
- **DB trigger（§7.3）依然保留**：service 是第一道，trigger 是保底；
  兩邊規則同源（都出自 §2.4 不變量表），整合測試對著不變量表逐條打。

### 9.4 技術選型

- **Server**：Rust，`axum` + `rusqlite`（或 `sqlx` sqlite）+ `tower` middleware；
  migration 用 `refinery` 或 sqlx migrate。前端是一個網頁加一支原生 JavaScript，
  編進 server binary：沒有建置步驟、沒有外部套件，只呼叫 Management API，權限全由 service 判斷。
  （v0.10 前寫的是 `askama` SSR + htmx；API 先完成了，網頁直接當它的客戶端，就不必為每個表單
  再寫一份 server 端處理。）
- **Client**：Rust static binary（musl；agent 只寫 hash 字串進 shadow、不驗證密碼，
  musl 無 yescrypt 不影響 agent 本身），依賴 `portal-types`——
  快照序列化/反序列化同一份型別，天然不漂移。
- 部署：server 單 binary + 單 `.db` 檔 + systemd；client 單 binary + timer。

## 10. 資源：Storage 與存放區

資源分兩層：admin 註冊的**資源池**（目前只有 storage，未來加 GPU），以及資源池上一棵**存放區**的樹，
每個存放區歸屬於一個 group。權限走純 POSIX：一個存放區就是一個目錄，只屬於一個 group，不使用 ACL。

v0.13 起，storage 底下每一層都是同一種東西。之前是三種：系統自動建的模板目錄、存放區、子分區，
層數固定，位置由模板決定；現在分區、分類、專案、`preprocessed/` 都是存放區，層數不限，位置就是在樹上建立它的地方。

### 10.1 概念

| 概念 | 定義 |
|---|---|
| **Storage** | `resources` 表 `kind='storage'` 的一列，以 **NAS 上的位置**登記：位址加路徑，例：`10.0.0.7` 與 `/mnt/MainPool/Storage`。運算節點把它掛在哪裡由各節點決定；storage 可以另記一個**伺服器上的路徑**（v0.29，例：`/data/nas07`），只用來顯示：每個存放區都標出它在伺服器上的位置（`/data/nas07/Dataset/Audio/AVSR`），使用者才知道去哪裡找。必須綁定單一 team：不同 team 的 gid range 可以重疊，共用一台 NAS 會撞號。它是樹的根，自己沒有 group |
| **專案** | 就是 group（網頁上稱「專案群組」，強調一個專案 = 一個群組）。一般 user 可以自建並成為 owner 與第一個成員，gid 自動配號；每人可擁有的 group 數受 `teams.max_owned_groups` 限制（預設 10），避免耗盡 gid range |
| **存放區**（volume） | 樹上的一個節點，也就是 NAS 上的一個目錄。每一個都屬於一個 group，有自己的讀寫權限，以及「誰能在它底下建立下層」。路徑是上層的路徑加自己的名稱，例：`Dataset/Audio/AVSR` |
| **分區、分類** | 不是另一種東西，只是慣用的稱呼：管理員建在 storage 第一層的存放區（`Dataset`、`Models`、`Code`、`Other`）叫分區，分區底下用來歸類的（`Audio`、`Image`、`LLM`）叫分類。它們屬於一個管理用的 group（例：`lab-admin`），那個 group 的 owner 與 admins 就是能調整結構的人 |
| **模板** | `volume_templates` 的資料列：建立存放區時連同建立哪些下層。它不決定存放區放在哪裡。可以不用 |

使用情境：

```
10.0.0.7:/mnt/MainPool/Storage/        storage：只有 team admin 能建第一層
├── Dataset/         lab-admin         不開放；下層預設模板 dataset
│   ├── Audio/       lab-admin         開放其他人建立下層
│   │   └── AVSR/    avsr              ← 一般使用者建的，套 dataset 模板
│   │       ├── raw/
│   │       └── preprocessed/          開放建立下層，預設歸建立者自己
│   │           └── alice/   alice（user group）
│   └── Image/  Text/  Other/
├── Models/     lab-admin         不開放；下層預設模板 models
│   └── LLM/         lab-admin         開放其他人建立下層
│       └── Llama-3.1/   llama-3-1
│           └── adapters/              開放建立下層，預設歸建立者自己
│               └── bob/     bob
└── Code/            lab-admin         開放其他人建立下層；不套模板
    └── AVSR/        avsr
```

### 10.2 權限模型

**讀寫**：每個存放區有 `group`、`group_mode`（`ro` / `rw`）、`other_mode`（`none` / `ro` / `rw`）。
對應到目錄就是 `root:<group>` 加權限位元：

| 位元 | 值 |
|---|---|
| 特殊位元 | setgid 一律設（新檔案繼承 group）；底下有存放區的目錄再加 sticky |
| owner（固定 root） | `rwx` |
| group | `ro` → `r-x`，`rw` → `rwx` |
| other | `none` → `---`，`ro` → `r-x`，`rw` → `rwx` |

- **有效權限**：`user ∈ group → group_mode，否則 other_mode`。POSIX 對 group 成員只看 group 位元，
  所以強制 `other_mode ≤ group_mode`。portal 用同一個函式顯示「我對每個存放區的權限」。
- **其他人就是 other 位元**：不在 group 裡的人。要讓 team 裡每個人用同一種權限，存放區歸 team-everyone（不變量 10）：
  它就是成員為所有人的 group，NAS 上靠 team 的 gid 進去，不靠 other 位元。「專案可寫、其他人唯讀」這種一個目錄兩種權限才用 other 位元。
  共享對象一律在 group 成員裡設定。
- **不同群組要不同權限**：在底下另建一個存放區，或另建一個 group。一個目錄不能同時給兩個 group 不同權限。
- **預設值**：群組成員可讀寫；其他人照群組的可見度。歸個人 user group 的存放區沒有可見度，其他人的權限照上一層。
- **群組的可見度**（v0.12）：`public`（公開）、`public_read`（公開可讀）、`private`（私密，v0.42 起是新專案的預設；之前是 `public_read`。team-everyone 和匯入的群組仍是 `public_read`），
  同時是該群組存放區 `other_mode` 的**預設值與上限**，分別是 `rw`（不超過 group_mode）、`ro`、`none`。
  改成更嚴格時，該群組所有未封存的存放區一起降下來；會讓別的群組放在底下的存放區走不到時，拒絕這次修改。user group 沒有上限。
  （v0.13 起上限只看存放區自己的 group，不再看上層的 group：上層其他人進不去時，下層本來就受下一條限制。）
- **必須走得到**：上層 `other_mode = none` 時，下層只能用同一個 group、它的子群組（v0.42，§2.12：子群組的成員都是它的成員），或上層 group 某個成員（經由子群組的也算）自己的 user group（那位成員以成員身分進得了上層）。
- **sticky bit**：底下有存放區的目錄加 sticky，成員無法改名或刪除那些目錄；
  副作用是該目錄這一層成員只能刪自己的檔案，子目錄內不受影響。

**建立下層**：和讀寫分開的權限，每個存放區各自設定，storage 本身也有一份。

| 設定 | 內容 |
|---|---|
| `child_policy` | 誰能在這裡建立下層：`managers`（預設，只有管理它的人）、`members`（加上 group 成員）、`everyone`（加上 team 內所有人）。網頁上是成員、其他人各一個勾選。storage 只有 `managers`（team admin）與 `everyone` |
| `child_owner` | 在這裡建立的存放區預設歸誰：`project`（建立時選一個 group 或當場新建，預設）或 `creator`（建立者自己的 user group）。只是預設值 |
| `child_template` | 在這裡建立時預設套用的模板，可以是空的（§10.3）|

要建立一個存放區，兩個條件都要成立：

1. **這個位置允許**：team admin、上層 group 的 owner 或 admin 一律可以；其他人看 `child_policy`。
2. **能代表它要歸屬的 group**：自己的 user group、自己是 owner 或 admin 的 group，或當場新建的 group
   （同一個請求裡建立，建立者是 owner，算進 `max_owned_groups`；存放區建不成時 group 也不會留下）。team admin 可以指定任何 group。
   一般成員不能替 group 建立：要嘛當場開自己的專案，要嘛建在自己名下。

其他規則：

- **可寫但沒開放建立下層**：成員只能直接 `mkdir`，目錄屬於這個存放區的 group（setgid 與核心模組保證），不是一個獨立的存放區。
- **唯讀，可建立下層**：`group_mode = ro` 加上開放。NAS 上目錄是 `r-x`，不能直接在裡面放檔案，只能放在自己建的下層裡。
  下層目錄由 agent 以 root 建立（§10.4），所以上層不需要對這些人開放寫入。
- `everyone` 只能用在其他人進得去的存放區（`other_mode ≠ none`）。之後其他人進不去了（改成 `none`，或 group 改成私密），自動降成 `members`。
- **誰管理一個存放區**：它自己 group 的 owner 與 admins，以及 team admin。上層的管理者管不到別的 group 建在底下的存放區；子群組的存放區例外，上層群組的 owner 與 admin 也管（v0.42，§2.12）。
  owner 與 admin 的差別：把存放區轉給別的 group 要兩邊的 owner（或 team admin），admin 不行。
- **轉給別的 group 後自動修正權限**（v0.37）：目錄不搬，最上層目錄下一輪就改成新 group；但裡面原有的檔案還是舊 group，而讀寫既有檔案看的是檔案自己的 group（§10.7），新 group 的成員因此碰不到。所以轉移時自動排一次「修正權限」（§10.8），算是轉移的人申請的，做完通知轉移的人。存放區已經有工作在排或在跑時，接在那個工作後面（`then_repair`，和匯入後接著修正同一個機制）；已經排著的修正權限開始時才讀設定，不用再排；正在封存或刪除的不排。從垃圾桶還原到別的 group（§10.4）也一樣，還原完接著修正。

### 10.3 模板

模板是一份 JSON，只描述建立存放區時**連同建立的下層**。建立時複製套用，之後修改模板不影響既有存放區：

```
{ "key": "dataset", "name": "Dataset", "group_mode": "rw",
  "subs": [
    {"name": "raw", "group_mode": "rw"},
    {"name": "preprocessed", "group_mode": "rw",
     "children": {"create": "everyone", "owner": "creator"}}
  ] }
```

- `subs` 可以再帶自己的 `subs`，最多 4 層。連同建立的下層和新存放區同一個 group；其他人的權限照可見度，且不會比上一層寬。
- `children` 是那一層的「建立下層」設定：`create` 對應 `child_policy`，`owner` 對應 `child_owner`。私密 group 套用時，`everyone` 變成 `members`。
- **預設套哪個模板**：建立時可以任選模板或不用。沒指定時，位置有開放建立下層（`child_policy ≠ managers`）就套它的 `child_template`，
  沒開放就不套。所以管理員在 `Dataset` 底下建分類 `Audio` 時不會多出 `preprocessed/`，使用者在 `Audio` 底下建專案時會。
- **往下傳**：不套模板建出來的存放區，`child_template` 沿用上層的（可改）。在 `Dataset` 設一次 `dataset`，底下的分類都跟著用。
  套模板建出來的，照模板寫的：預設沒有 `child_template`。被刪掉的模板不再是任何地方的預設。
- **路徑建立時定案**：上層的路徑加名稱，裡面沒有 group。之後 group 改名，或把存放區改給別的 group，目錄都不搬。
- **名稱在同一個上層底下只能用一次**，不分 group，先建先得，重複時 portal 拒絕建立。網頁預設填 group 的名稱。
  封存的存放區目錄還在 NAS 上，名稱仍然被佔用（封存與解除見 §10.4、§10.6）。
- 名稱是一個目錄名，可以有大寫、中文、中間的空白。不允許：空字串、以 `.` 開頭、
  含 `/` 或控制字元、頭尾有空白、超過 255 位元組。
- 模板由 system / org admin 維護，新增只要多一列。
- 兩筆預設模板：`dataset` 帶 `raw/` 與 `preprocessed/`，`models` 帶 `adapters/`。
  **`preprocessed/` 與 `adapters/` 預設 team 內所有人都能建立下層，歸建立者自己**：例如大家都能讀 Llama 的權重，各自在 `adapters/` 底下開自己的存放區做微調。

### 10.4 目錄的建立與維護

NAS 上的目錄要有人以 root 建立並設定 group 與權限。有兩種做法，**目前採用節點端**；
NAS 端 daemon 保留給不能在節點裝核心模組的環境。

**節點端：`portal-agent` 加 `portal_nfs`**

**運算節點預設不碰目錄（v0.20）**：建立、修正、封存存放區目錄的是執行 `portal-agent jobs` 的那一台（通常就是 portal 本機，§10.8），清單一變就做。運算節點的 `portal-agent sync` 只同步帳號、ssh 公鑰，並把存放區清單交給核心模組，所以 NAS 只需要對 jobs 那台保留 root。下面「每個節點都建立目錄」的做法仍然可用（安裝時加 `--provision`，或設定 `storage.provision = true`），但不再是預設。

NAS 上不裝任何東西。NAS 的匯出對所有運算節點保留 root（§10.5），每個節點的 agent 透過自己的 NFS 掛載操作：

1. **建立目錄**：使用者在 portal 新增存放區後，各節點的 agent 在下一輪同步看到，
   以 root 執行 `mkdir`、`chown root:<gid>`、`chmod`，上層先於下層。每一層都是存放區，所以沒有需要另外建立的中間目錄。
   多個節點會同時做同一件事：目錄已存在就不重建，
   但仍然檢查擁有者、group、權限，不對就改正，所以中途失敗的那一次不會留下錯的目錄。
   封存也由 agent 做：`chown root:root` 加 `chmod 000`，**永不刪資料**。解除封存後，下一輪把擁有者與權限改回來。
2. **寫入節點清單**：把每個未封存的存放區寫成 NAS 上的完整位置，交給核心模組（§10.7）。
3. **之後由模組維持**：使用者建檔、`chmod`、`chgrp`、搬移的當下，模組就套用所屬節點的 group 與權限，
   不需要定期掃描。

agent 用 storage 的位址與路徑在本機的掛載表裡找到掛載點。這個節點沒掛該 storage 時略過建立目錄，清單照寫。
帳號不需要同步到 NAS：NAS 只看請求裡的數字 uid 與 gid，使用者屬於哪些 group 由節點判斷。

agent 以 root 在使用者寫得到的目錄裡操作，所以每一步都相對於已開啟的目錄進行，遇到符號連結一律拒絕並回報。
storage 的根目錄本身由管理員建立，不存在時 agent 不建立任何東西。只使用、不負責建立目錄的節點，
在 agent 設定把 `provision` 關掉（§6.1）。模組的清單每一輪都比對，因為模組重新載入後清單是空的。

代價：任何一台節點的 root 都等於 NAS 上資料的 root，有 `sudo` 屬性（§2.8）的使用者因此能讀寫所有人的資料。
不能接受時，改成只對一台管理節點保留 root，目錄只由那台建立。

**NAS 端：daemon（`portal-nasd`）**

跑在 NAS 上的單一 binary（Synology = Linux，TrueNAS Core = FreeBSD），只依賴 `portal-types`。
輪詢 `GET /sync/v1/storage`（storage token，ETag = team serial），做三件事：

1. **同步帳號與群組**，讓 NAS 能在伺服器端查使用者的群組（§10.5）。
   - 不直接改 `/etc/passwd`、`/etc/group`：兩台都是設備型系統，手改會被蓋掉。
     TrueNAS 走 `midclt` API，Synology 走 `synouser` / `synogroup`，以 `AccountBackend` trait 隔開。
   - 建出來的帳號一律鎖定、不可登入、沒有 home。快照不含 hash 與 ssh key。
   - 只動 team ranges 內的 id；與 NAS 既有本機帳號撞名或撞號 → 跳過該筆並回報。
   - 同步後清掉 NAS 的群組快取，成員異動才會立刻生效。
2. **建立目錄**：`mkdir`、`chown root:<gid>`、`chmod`，上層先於下層。封存是 `chown root:root` 加 `chmod 000`，
   **永不刪資料**；清除由 admin 手動處理。
3. **修正權限**：定期掃描（預設 10 分鐘）。group 不對就 `chgrp`；group / other 權限位元補到
   至少等於存放區設定（只加不減）；目錄補 setgid。`mv`、`cp -p`、`rsync -p` 帶進來的都靠它。

修正是協作便利，不是安全邊界：檔案擁有者可以再把權限改回去，下次掃描會再修。

快照與回報：

```
GET /sync/v1/storage
Authorization: Bearer aps_xxxxxxxx
If-None-Match: "57"

{
  "serial": 57,
  "storage": {"name": "nas07"},
  "users":  [{"username": "alice", "uid": 5001, "gid": 5001}],
  "groups": [{"name": "alice",    "gid": 5001, "members": []},
             {"name": "llm-proj", "gid": 6501, "members": ["alice", "bob"]}],
  "volumes": [
    {"id": 10, "path": "Dataset",                                         "gid": 6500, "mode": "3775", "state": "active"},
    {"id": 11, "path": "Dataset/Audio",                                   "gid": 6500, "mode": "3775", "state": "active"},
    {"id": 12, "path": "Dataset/Audio/imagenet",                          "gid": 6501, "mode": "3775", "state": "active"},
    {"id": 13, "path": "Dataset/Audio/imagenet/raw",                      "gid": 6501, "mode": "2775", "state": "active"},
    {"id": 14, "path": "Dataset/Audio/imagenet/preprocessed",             "gid": 6501, "mode": "3775", "state": "active"},
    {"id": 15, "path": "Dataset/Audio/imagenet/preprocessed/alice-224px", "gid": 5001, "mode": "2775", "state": "active"}
  ]
}
```

daemon 套用後 `POST /sync/v1/storage/status` 回報已套用的 serial 與問題列表，portal 顯示在 storage 頁。

**改名、刪除、垃圾桶（v0.21）**：存放區的目錄只由執行 `portal-agent jobs` 的那台（通常是 portal 本機）建立、改名、搬移與刪除，都是工作（§10.8）；紀錄在 NAS 上做完之後才跟著改。

- **改名**（`POST /volumes/{v}/rename {name}`）：目錄在 NAS 上改名，底下的存放區跟著搬，紀錄裡的路徑一起更新。群組的 owner、admins 可以改；直接在 storage 底下的分區只有 team admin 能改。新名稱從申請起就被保留，舊名稱到做完為止都還佔著。
- **移動**（v0.40，同一個請求帶 `parent`：`{parent, name?}`）：搬到同一個 storage 的另一層底下（`parent` 是那一層的存放區，`null` 是 storage 第一層），可以順便改名。在 NAS 上一樣是一次 `rename`，不複製，所以和資料量無關；不同 storage 是不同的 dataset，不能移。
  - 誰能移：和改名一樣要管得了這個存放區（分區只有 team admin），而且要能在目的地建立存放區（那一層的「可建立下層」，§10.2）。目的地是別的群組的「其他人：無」存放區時，要符合「必須走得到」（§10.2）。不能移到自己或自己底下。
  - 工作種類仍是 `rename`，目標是新路徑。機器做完後，紀錄的上一層改成新路徑上一層的那個存放區。機器領工作時，目的地已經改名、移走或封存的話，工作取消（「the place it was to go is not there any more」），什麼都不動。
  - 操作：存放區頁「改名、移動與封存」分頁按「移動」，到存放區瀏覽一層一層走到要放的地方，按「移到這裡」（§10.9）；自己現在那一層、自己底下和別的 storage 都沒有這個按鈕。稽核紀錄是 `volume.move`；通知寫「移動「名稱」到 新的上一層」。
- **刪除**（`POST /volumes/{v}/remove`）：只刪空的存放區，目錄和紀錄一起刪；機器用 `rmdir`，裡面有任何東西就會失敗，不可能誤刪資料。底下有存放區（包括在垃圾桶裡的）時拒絕。群組的 owner、admins 可以刪。
- **封存**（`DELETE /volumes/{v}`）：目錄先改成 `root:root 0700`，再搬進 storage 根目錄下的 `.trash/<id>-<名稱>`；`.trash` 本身是 `root:root 0700`。紀錄的路徑改成垃圾桶裡的位置，原本的名稱立刻可以再用。存放區名稱不能以 `.` 開頭，所以 `.trash` 不會和存放區撞名。封存後自動排一個「計算大小」的工作，把佔用的位元組記在 `trash_bytes`。
- **還原**（`POST /volumes/{v}/restore {name?, group?}`）：從垃圾桶搬回上層底下，可以換一個名稱（原名稱已被用掉時）；之後工作程式依存放區設定把擁有者與權限改回來。換了 group 時，還原完接著修正權限（§10.2）。
- **永久刪除**（`POST /volumes/{v}/purge`）：只有 team admin，只對垃圾桶裡的存放區。工作程式刪掉目錄和裡面所有東西（不跟隨任何連結），然後紀錄消失。這是系統裡唯一會刪資料的地方；取代原本的「刪除紀錄」。storage 頁列出垃圾桶內容與大小，由大到小。
- 封存的存放區不再出現在節點的清單上：它的目錄在垃圾桶裡，沒有節點需要管它。

### 10.5 NAS 與運算節點設定

**節點端做法的匯出設定**

- 對執行 `portal-agent jobs` 的那一台保留 root（運算節點預設不建立目錄，不需要；用 `--provision` 安裝的節點才要）：Linux 與 Synology 是 `no_root_squash`，TrueNAS 是 Maproot User 設為 `root`。
- NAS 不要在伺服器端查群組（Linux NFS 服務的 `--manage-gids`、TrueNAS 的「Support >16 groups」），
  除非 NAS 上有同一份帳號。開著的話 NAS 會丟掉請求帶來的附加群組，改用自己查到的。
- NFSv4 用數字 id：TrueNAS 勾「NFSv3 ownership model for NFSv4」；Linux 客戶端預設就是。

下面 TrueNAS Core 與 Synology 兩段是 NAS 端 daemon 做法的設定。

**TrueNAS Core（NFSv4）**

- 勾「Support >16 groups」，不勾「NFSv3 ownership model for NFSv4」（兩者在介面上互斥）。
- 這是名稱對應模式：運算節點 `/etc/idmapd.conf` 的 `Domain` 要和 TrueNAS 的 NFSv4 網域一致。
- 上線順序：先讓 daemon 同步完帳號 → 確認網域一致 → 再切換上面兩個選項。
  順序反了，檔案會全部顯示成 `nobody`。
- 可選：在 Tunables 加 `vfs.nfsd.enable_stringtouid=1`、`vfs.nfs.enable_uidtostring=1`
  保留數字模式。這是介面不允許的組合，TrueNAS 升級後要重新驗證。

**Synology（NFSv3）**

- 需要開啟伺服器端查群組（Linux NFS 服務的 `--manage-gids`）。DSM 有沒有介面選項、
  系統更新後會不會被還原，**待實機驗證**。
- 開不了時的退路：節點裝 `portal_nfs`（§10.7），或設 `teams.max_groups_per_user`（建議 12），portal 拒絕超額加入。
  NFS 預設只帶 16 個附加群組，節點本機群組也會佔名額。

**運算節點**

- NAS 照常掛載（fstab / autofs，不在 portal 管理範圍），掛在哪個路徑都可以：portal 與核心模組認的是 NAS 上的位置（§10.1、§10.7）。
- umask 設 002（`pam_umask`）。每個 user 都有自己的 user group，所以 home 不會變成別人可寫。
- 容器內預設 umask 是 022，要另外設；沒設的話靠 daemon 事後修正。

**daemon 啟動**：試跑可以放 tmux；正式使用改成開機自動啟動
（TrueNAS 的 Init Script、Synology 的排程任務），否則 NAS 重開後同步會停掉。

### 10.6 權限、API、Schema

| 能力 | 誰可以 |
|---|---|
| 註冊 storage（名稱、位址、路徑）、維護模板 | system、org admin |
| 設定 storage 第一層的 `child_policy`、`child_template` | team admin 以上 |
| 簽發 storage token | system、org admin、team admin |
| 自建專案（受 `max_owned_groups` 限制） | team 內任何 user |
| 建立存放區 | 位置允許（§10.2），而且能代表歸屬的 group |
| 修改權限與建立下層的設定、封存、**解除封存** | team admin 以上、該 group 的 owner 與 admins |
| 把存放區轉給別的 group | team admin 以上；兩邊 group 的 owner |
| 解除封存並改給別的 group、刪除封存的紀錄 | team admin 以上 |

```
GET/POST/PATCH/DELETE /teams/{team}/storages     # resources kind='storage'；system / org admin
PATCH  /storages/{s}                             # {name?, nfs_host?, nfs_path?, server_path?}：org admin（server_path：絕對路徑，null 或空字串 = 不顯示）；{child_policy?: managers|everyone, child_template?}：team admin
GET/POST/DELETE /storages/{s}/tokens             # storage token（給 portal-nasd），明文只顯示一次
GET/POST/PATCH/DELETE /volume-templates          # system / org admin
POST   /teams/{team}/groups                      # 一般 user 也可呼叫：自建專案，受 max_owned_groups 限制
POST   /storages/{s}/volumes                     # 建在 storage 第一層
POST   /volumes/{v}/children                     # 建在 v 底下
                                                 #   兩者的內容相同：{name, group? | new_group?: {name, display_name?, visibility?},
                                                 #   template?, group_mode?, other_mode?}
                                                 #   group 與 new_group 都不給：位置的 child_owner 是 creator 時歸建立者自己，否則 422
                                                 #   template 不給：位置的預設；null：不套
                                                 #   回傳新存放區與模板連同建立的下層，新存放區在前；名稱已被使用回 409
GET    /groups/{g}/volumes                       # 這個 group 的存放區，含封存的
GET    /volumes/{v}                              # 含直接的下層 children
PATCH  /volumes/{v}                              # {group?, group_mode?, other_mode?, child_policy?, child_owner?, child_template?}
                                                 #   group 換了：自動排修正權限，有工作時接在它後面（§10.2）
DELETE /volumes/{v}                              # 封存：搬進垃圾桶（不刪資料）；底下的要先封存。回 202 與工作
POST   /volumes/{v}/restore                      # {group?, name?}：從垃圾桶還原。不給 group：回原本的 group，它的管理者可以做
POST   /volumes/{v}/rename                       # {name?, parent?}：改名或移到同一個 storage 的另一層（v0.40，parent null = 第一層），底下跟著搬；分區只有 team admin
POST   /volumes/{v}/remove                       # 刪除空的存放區（目錄與紀錄）
POST   /volumes/{v}/purge                        # 永久刪除垃圾桶裡的存放區，team admin
GET    /me/volumes                               # 我對每個存放區的有效權限

GET    /sync/v1/storage                          # portal-nasd 拉快照（無 hash、無 ssh key）
POST   /sync/v1/storage/status                   # portal-nasd 回報已套用 serial 與問題列表
GET    /sync/v1/nodes                            # portal-agent 拉存放區清單：位址:/路徑、gid、權限、狀態（team token）
```

**封存與解除**（v0.21 起封存是搬進垃圾桶，見上方「改名、刪除、垃圾桶」；以下「鎖成 000」與「刪除紀錄」是 v0.20 以前的做法）：封存把目錄鎖成 `root:root 000`，紀錄留著並**保留原本的 group**，所以那個 group 的 owner 與 admins 可以自己解除封存，
權限照封存前。上層也封存了的話要先解除上層。名稱在紀錄刪除前一直被佔用。team admin 可以**刪除紀錄**釋出名稱：
portal 忘掉它，NAS 上的目錄與資料不動；要重用同一個名稱前，先在 NAS 上把舊目錄刪掉或改名，否則新存放區會接手裡面的舊資料。
group 被刪掉時，它封存的存放區失去 group，之後只有 team admin 能解除封存，並且要指定新的 group。

```sql
-- resources 加上 kind（§7.2）；kind='storage' 時 team_id 必填，meta 存 NAS 位址與路徑（nfs_host、nfs_path）
-- 以及第一層的 child_policy、child_template
ALTER TABLE teams ADD COLUMN max_owned_groups    INTEGER NOT NULL DEFAULT 10;  -- 每人可擁有的 group 數
ALTER TABLE teams ADD COLUMN max_groups_per_user INTEGER;                      -- 每人可加入的 group 數；NULL = 不限（§10.5 的退路）
ALTER TABLE machine_tokens ADD COLUMN resource_id INTEGER
      REFERENCES resources(id) ON DELETE CASCADE;       -- 非 NULL = storage token

CREATE TABLE volume_templates (
  key  TEXT PRIMARY KEY,                   -- 'dataset' | 'models' | …
  name TEXT NOT NULL,
  spec TEXT NOT NULL                       -- JSON（§10.3）
) STRICT;

CREATE TABLE volumes (                     -- 每一層都在這張表
  id          INTEGER PRIMARY KEY,
  resource_id INTEGER NOT NULL REFERENCES resources(id) ON DELETE RESTRICT,  -- storage
  group_id    INTEGER REFERENCES groups(id) ON DELETE SET NULL,   -- 封存後仍保留；group 被刪時才清空
  parent_id   INTEGER REFERENCES volumes(id) ON DELETE RESTRICT,  -- NULL = storage 第一層
  template    TEXT NOT NULL DEFAULT '',    -- 建立時的模板 key 或 ''，僅記錄
  name        TEXT NOT NULL,
  path        TEXT NOT NULL,               -- 相對 storage 根目錄：上層的路徑加名稱；建立時定案
  group_mode  TEXT NOT NULL CHECK (group_mode IN ('ro','rw')),
  other_mode  TEXT NOT NULL CHECK (other_mode IN ('none','ro','rw')),
  child_policy TEXT NOT NULL DEFAULT 'managers'
               CHECK (child_policy IN ('managers','members','everyone')),
  child_owner TEXT NOT NULL DEFAULT 'project' CHECK (child_owner IN ('project','creator')),
  child_template TEXT,                     -- 在這裡建立下層時預設套用的模板
  created_by  INTEGER REFERENCES users(id) ON DELETE SET NULL,
  archived_at INTEGER,
  UNIQUE (resource_id, path),              -- 封存的也算：名稱在同一個上層底下不分 group 唯一
  CHECK (other_mode <> 'rw' OR group_mode = 'rw'),            -- other ≤ group
  CHECK (group_id IS NOT NULL OR archived_at IS NOT NULL)     -- 未封存的一定有 group
) STRICT;
```

不變量（比照 §2.4，app 層檢查加 trigger 保底）：

1. volume 的 group 必須和 storage 同 team。
2. group 名下有未封存的 volume → 不可刪（`ON DELETE SET NULL` 會撞上最後一條 CHECK）。user group 也算：刪 user 前，
   先把他名下的存放區轉給其他 group 或封存。
3. storage 有未封存的 volume → 不可刪；有 storage 的 team 不可刪。
4. 封存的 volume 保留 `group_id`，不妨礙刪除那個 group：刪除時清成 NULL。
5. volumes 的任何異動都讓 team serial +1。
6. 同一個 storage 上 `path` 不重複，封存的也算：名稱在同一個上層底下不分 group 只能用一次（§10.3）。

領域層（接 §9.2）：

```
enum ResourceKind { Generic, Storage { nfs_host, nfs_path, child_policy, child_template } }   // 未來加 Gpu { … }
Volume { id, storage, group: Option<GroupId>, parent, path, group_mode: Rw, other_mode: OtherMode,
         child_policy, child_owner, child_template, archived_at }
TemplateSpec { key, name, group_mode, subs: Vec<SubSpec> }
SubSpec { name, group_mode, children: Option<ChildSpec { create, owner }>, subs: Vec<SubSpec> }

// core::storage —— 純函式，portal 顯示與 nasd 快照共用
fn effective_access(is_member, group_mode, other_mode) -> Access        // None | ReadOnly | ReadWrite
fn dir_mode(group_mode, other_mode, has_children: bool) -> u32          // 2750 … 3777
fn volume_path(parent, name) -> String                                  // 上層的路徑加名稱；第一層就是名稱
fn nfs_target(host, root, path) -> String                               // "位址:/路徑"，存放區在 NAS 上的位置
fn kmod_nodes(host, root, rules: &[NodeRule]) -> String                 // 寫進 portal_nfs 的節點清單（§10.7）

StorageService   註冊 storage、第一層的設定、token
VolumeService    create(Place::Storage | Place::Below, NewVolume) / update / archive / restore / forget
GroupService     create 多一條自建專案的 authorize 分支 + max_owned_groups 檢查；VolumeService::create 當場建 group 時也走它

// portal-nasd
trait AccountBackend { fn apply(&self, users, groups) -> Vec<Problem>; fn flush_group_cache(&self) }
TrueNasBackend（midclt）/ SynologyBackend（synouser、synogroup）
```

### 10.7 運算節點核心模組 `portal_nfs`

NFS 的 AUTH_SYS 每個請求只帶一個主要 gid 和最多 16 個附加群組。使用者加入的 group 超過這個數量時，
排在後面的 group 的目錄會被 NAS 拒絕。`portal_nfs` 是裝在運算節點上的核心模組，從客戶端解決這件事，
並且讓存放區底下的檔案一律帶著存放區設定的 group 與權限。
**NAS 端不需要任何設定，也不需要 daemon 配合**。原始碼在 `kmod/portal_nfs/`。

**節點清單**

模組的設定是一份清單，每一層存放區各一行，寫的是 **NAS 上的位置**，不是節點上的掛載路徑：

```
# gid  group  other  位址:/NAS 上的路徑
6501 rw none 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio
6502 rw ro   10.0.0.7:/mnt/MainPool/Storage/Dataset/Video
6501 rw ro   10.0.0.7:/mnt/MainPool/Storage/Dataset/Text
6501 ro ro   10.0.0.7:/mnt/MainPool/Storage/Dataset/Text/raw
6503 rw none 10.0.0.7:/mnt/MainPool/Storage/Models/llama
6504 ro none 10.0.0.7:/mnt/MainPool/Storage/Code/trainer
commit
```

- **清單是平的**：樹上每一層存放區都是寫出完整路徑的一行，順序不拘。這裡把清單裡的每一行稱為節點。
- **一個檔案歸哪個節點管**：從它所在的位置往上找，第一個出現在清單裡的目錄。
  `Dataset/Audio/a/b/x` 歸 `Dataset/Audio`；`Dataset/Text/raw/x` 歸 `Dataset/Text/raw`，
  `Dataset/Text/notes.txt` 歸 `Dataset/Text`。往上找不到的不歸模組管，例如同一台 NAS 上的 `/home`。
  分區與分類（`Dataset`、`Dataset/Audio`）也是存放區，同樣各有一行：直接放在裡面的檔案歸管理用的 group。
- **為什麼寫 NAS 上的位置**：掛載之後，核心是用「伺服器位址、匯出路徑、掛載點以下的相對路徑」認得每個物件。
  同一個匯出掛在哪裡、掛的是整個 storage 還是其中一個子目錄、容器裡又 bind mount 到哪裡，
  算出來都是同一個位置。伺服器以實際連線的位址比對，掛載時寫主機名稱或 IP 都一樣。
- **查找成本與清單長度無關**：清單在核心裡是一棵依路徑分段的樹，所有節點放在同一張雜湊表。
  查找時沿著物件的路徑往下走，每一段查一次表，記住經過的最後一個節點，走出樹就停。
  實測 10 筆與 100,010 筆的清單，每次查找檢查的表項數相同。
- **寫入方式**：寫進 `/proc/fs/portal_nfs/nodes`，最後一行 `commit` 才整份取代舊清單。
  有任何一行不合法，或沒有 `commit`，舊清單維持不變。由 agent 依快照寫入（§10.4）。

**行為一：主要 gid 覆寫**

使用者操作某個物件時，同時符合下面兩個條件，這次 NFS 請求就以該物件的 group 當主要 gid 送出：

- 該 group 是清單裡某個節點的 group；
- 使用者是該 group 的成員。這是用節點本機完整的群組清單判斷，沒有 16 個的限制。

uid 永遠不變，所以擁有者檢查、other 權限、非成員的拒絕都仍然由 NAS 執行。
不符合條件時請求原樣送出，行為和沒裝模組一樣。

這一項只看 group，不看路徑。清單以外的目錄只要 group 是某個節點的 group，成員同樣進得去；
但清單以外模組不會改任何東西，新檔案的 group 與權限照 NFS 原本的規則。

| 操作 | 用誰的 group |
|---|---|
| 進入目錄、列目錄、讀寫既有檔案、`stat` | 該目錄或檔案自己的 group |
| 刪除、連結 | 所在目錄的 group |
| 在節點之下建立 | 節點的 group 當主要 gid，所在目錄的 group 保證排進附加群組 |
| 在清單以外建立 | 主要 gid 不變，所在目錄的 group 保證排進附加群組 |
| 跨目錄搬移 | 新目錄的 group 當主要 gid，舊目錄的 group 保證排進附加群組 |

**行為二：節點的 group 與權限覆寫**

物件在某個節點之下時（不論操作者是不是成員），下列操作的結果一律是該節點的設定：

| 操作 | 結果 |
|---|---|
| 建立檔案 | group 是節點的 group；group 與 other 的讀寫位元依節點設定；執行位元只在擁有者有執行權時才給 |
| 建立目錄 | group 是節點的 group；group 與 other 位元依節點設定；一律加 setgid |
| `chmod` | 擁有者位元照使用者給的，group 與 other 位元改回節點的設定 |
| `chgrp` | 改回節點的 group |
| 從別的目錄搬進來 | 對被搬的那一個補一次修正；目錄裡原有的內容不動 |

節點的 `group`、`other` 對應的位元與 §10.2 相同：`ro` 是目錄 `r-x`、檔案 `r--`，`rw` 是目錄 `rwx`、檔案 `rw-`，`none` 是全無。

結果只看節點，不看上一層目錄現在的 group 與權限，所以舊資料夾的設定不對也不會傳給新檔案。
umask 不影響結果，§10.5 要求節點與容器設 umask 002 這件事，在裝了模組的節點上不再需要。
root 不受這些規則限制：agent 就是用 root 建立節點目錄並設定權限。

**設定**

| 項目 | 說明 |
|---|---|
| `/proc/fs/portal_nfs/nodes` | 節點清單。讀出來是目前生效的那一份 |
| `enabled` | 總開關 |
| `rewrite` | 行為二的開關 |
| `stats`、`hooks` | 唯讀計數，供排查 |

後四個在 `/sys/module/portal_nfs/parameters/`，可隨時修改。

**實作**

- 攔截的是 `nfs.ko` 裡 VFS 呼叫進來的函式（權限檢查、查找與重新驗證、建立、刪除、搬移、
  `setattr`、開檔、開目錄、讀目錄、`getattr`），NFSv3 與 NFSv4 共用這一組。用 ftrace 把呼叫轉到
  模組的包裝函式，包裝函式換上身分、改寫參數、呼叫原函式、再換回來。
- 物件在 NAS 上的位置取自核心 NFS 客戶端自己的函式，也就是產生 `/proc/mounts` 來源欄的那一個。
  只有會改變東西的操作（建立、`chmod`、`chgrp`、搬移）才計算；權限檢查這類頻繁的操作只做一次 gid 查表。
- 換上的身分是目前身分的複本，只改 fsgid。複本有快取，權限檢查在不可睡眠的路徑上也能用；
  快取沒命中時回報需要重試，由核心改走可睡眠的路徑。
- 新版核心讀寫檔案與讀目錄用的是開檔當下 VFS 存在 `file` 上的身分，所以開檔時一併換掉。
- 建檔時模式參數先改寫再送出。客戶端（NFSv3 帶 ACL 時）或伺服器（NFSv4.2）若又套一次 umask，
  或目錄的 setgid 給了別的 group，模組在同一次呼叫內補一個 SETATTR。
- 任何一個需要的函式找不到，模組拒絕載入，不會半套生效。模組出錯或被卸載時，結果是原本的 NFS 行為。

**與其他部分的關係**

- 裝了模組的節點不依賴 §10.5 的伺服器端查群組，也不依賴 `teams.max_groups_per_user` 的退路。
- 節點目錄由 agent 以 root 建立（§10.4），模組不建立目錄、不封存。每一層存放區在清單裡是自己的一行，
  底下用它自己的 group，所以「任何人可在這裡建立下層、歸建立者自己」可以實現。
- 定期掃描修正權限（§10.4 的 NAS 端做法）在所有節點都裝了模組後不再必要。
- 沒裝模組的節點、不是 Linux 的客戶端，行為不變。

**限制**

- 節點之下無法用 `chmod` 把單一檔案設成私有。
- 硬連結進來的檔案、被搬進來的目錄裡既有的內容、加入清單之前就存在的資料，不會修正。
- 清單裡的位址必須是節點實際連到的 NAS 位址，不接受主機名稱。NAS 有多個位址、節點又經由不只一個位址掛載時，
  每個位址都要列：NFSv4.1 以後，同一台伺服器的第二個掛載會沿用第一個掛載的連線。
- 路徑是掛載時寫的路徑（`/proc/mounts` 的來源欄）。NFSv4 伺服器若設了虛擬根目錄，掛載路徑和 NAS 上的實際路徑不同，
  清單要用掛載路徑。
- 以 file handle 而不是路徑開啟的物件，不套用行為二。
- ACL、xattr 沒有處理。
- 依賴 `nfs.ko` 內部函式的名稱與簽名，核心升級要重新編譯並跑測試；Secure Boot 的機器要簽章（DKMS + MOK）。
- 卸載時會等進行中的 NFS 呼叫結束，NAS 無回應時會卡住。

**驗證狀態**：在核心 6.8 與 7.0 上，對 Linux `nfsd` 以 NFSv3、v4.1、v4.2 各跑過一輪自動測試（`kmod/portal_nfs/test/`，378 項），全部通過，包含 Ubuntu 22.04、24.04、26.04 的映像。v0.42 加上子群組的情境後共 462 項，在最小 initramfs 的核心 6.8 與 7.0 上全部通過；Ubuntu 映像還沒用新版重跑。從 portal 建存放區、agent 建目錄並寫入清單、到使用者在節點上讀寫的整條線，另有一份在 QEMU 裡跑的測試（`test/e2e-vm.sh`，67 項），同樣在核心 6.8 與 7.0 上通過。Synology 與 TrueNAS 實機、6.3 以前的核心、x86_64 以外的架構都還沒測。

**清單裡的目錄本身（v0.21）**

- 運算節點上的 portal_nfs 模組會保護清單裡的目錄（portal 的 volume）本身。對清單目錄 `rmdir`、把清單目錄改名或搬走、或把別的目錄改名到清單目錄的路徑上（會取代它；即使該目錄目前不存在也一樣），一律回傳 `EPERM`，請求不會送到 NAS。
- 這對所有人都有效，包括 root，也不受 `rewrite` 開關影響；只有關掉總開關 `enabled` 或卸載模組，才恢復原本的 NFS 行為。拒絕次數記在 `stats` 的 `refused`。
- 判斷方式和找「誰管一個檔案」相同：用目錄在 NAS 上的路徑查清單，必須正好是清單裡的一行。只保護清單目錄本身：目錄裡的檔案與沒有列在清單裡的子目錄照常建立、改名、刪除；通往 volume 途中、本身不在清單裡的目錄（例如存放區根目錄、樣板目錄）不受保護；`mkdir` 也不受影響。
- volume 的建立、改名、封存與刪除只由 portal 自己的機器進行，那台機器不載入這個模組；NAS 本身與沒有載入模組的客戶端不受這項限制（它們靠目錄是 root 擁有、上層有 sticky bit）。

### 10.8 NAS 上的工作：匯入舊資料夾與修正權限

把 NAS 上既有的資料夾搬進存放區，以及把存放區裡現有內容的群組與權限改成存放區的設定，都要有人以 root 在 NAS 上動手。
portal 只負責排工作與顯示進度；動手的是一台掛著 NAS、保留 root 的機器，執行 `portal-agent jobs`，通常就是 portal 自己那台。

**`portal-agent jobs`**

- 常駐的 systemd 服務（`account-agent-jobs.service`），每 5 秒問 portal 有沒有工作。安裝：安裝指令加 `--jobs`（§6.1）。
- **不同步帳號**：不動本機的 `passwd` / `shadow` / `group`，也不放 ssh key、不裝核心模組，所以可以放在不是給使用者登入的機器上。
- **存放區的目錄立刻建立**：存放區清單一有變動就照 §10.4 建立、修正、封存目錄，不必等運算節點的下一輪同步（這台的設定是 `storage.provision = true`，`--jobs` 安裝時自動寫入）。
- 任何發行版都可以，只需要靜態的 `portal-agent`。

**掛載點**

- team 的一份清單，每筆是 NAS 位址加路徑：NAS 實際分享出來、執行工作的機器掛載的那一層。例：storage 在 `/mnt/MainPool/DS/ManagedData`，掛載點是 `/mnt/MainPool/DS`。team 內所有人看得到；**只有 system admin 能新增、移除**：它決定執行工作的那台機器要掛載什麼，動到的是 portal 這一側的系統，不是 team 或 org 的事。
- storage 的路徑在某個掛載點底下（同一台 NAS），就是被它涵蓋；有好幾個時取最深的。
- **不檢查**清單和 storage 的關係：沒涵蓋任何 storage 的掛載點單純沒有作用，之後登記的 storage 只要在它底下就自動套用。
- 遷移只能在同一個掛載點裡做（見下面的條件），所以它同時劃出「使用者可以從哪裡搬」的範圍。
- **自動掛載**（v0.14）：機器同步存放區清單時一併拿到掛載點（`GET /sync/v1/nodes` 的 `mounts`）。`portal-agent jobs` 把還沒掛上的掛到 `/mnt/account-portal/{位址}/{路徑}`（`mount -t nfs -o rw,hard,nosuid,nodev,retry=0`），開機後第一輪就掛回來，所以不需要寫 fstab。已經由別的掛載（它本身或它的上層）看得到的不再掛。
- **只在有權限時做**：行程是 root 而且有 `CAP_SYS_ADMIN`，機器上也有 `mount.nfs`，才會執行；否則整段略過，記一行原因，交給管理員手動掛載。掛不上（NAS 拒絕、連不到）時記下原因，每分鐘再試，其他掛載點與工作不受影響。**不自動卸載**：從清單移除的掛載點留在機器上。設定檔 `storage.automount = false` 可以關掉。

**匯入舊資料夾**（team admin；有掛載點涵蓋 storage 時，存放區的管理者也可以）

- 指定舊資料夾在 NAS 上的絕對路徑，以及搬什麼：`contents`（裡面的每一項，各自用原名搬進來，舊資料夾留下空殼）或 `folder`（整個資料夾，成為存放區裡的一個子資料夾）。
- 每一項都是 NAS 上的一次 `rename`，不複製，所以和資料量無關，瞬間完成。條件：
  - 舊資料夾和 storage 在 NAS 的**同一個檔案系統**（同一個 dataset）；
  - 執行的機器用**同一個掛載**看得到兩邊（Linux 不能跨掛載點改名，同一個匯出掛兩次也不行）：掛它們共同的上層。
  - 不符合就拒絕並說明原因，不會退回成複製。
- 舊資料夾不能在 storage 裡面，也不能包住 storage：那裡的目錄歸 portal 管。
- 存放區裡已經有同名的東西時，那一項留在原地並列為問題，不覆蓋。
- 搬進來的東西保留原本的擁有者、群組、權限，立刻可用；群組與權限交給「修正權限」。
- 決定的是「誰的資料變成誰的」。team admin 可以搬 storage 以外的任何資料夾。
- 存放區的管理者（group 的 owner、admins）只在有掛載點涵蓋這個 storage 時可以搬，而且只能搬**同一個掛載點底下、擁有者是自己**的資料夾：portal 把申請人的 uid 交給執行的機器，機器確認舊資料夾的擁有者就是這個 uid 才動手。

**修正權限**（該存放區的管理者：group 的 owner、admins，或 team admin）

- 走過存放區底下的每一個檔案與資料夾，套用和核心模組（§10.7）對新檔案相同的規則：群組改成存放區的 group；
  group 與 other 的權限位元照存放區設定；資料夾加 setgid；檔案只在擁有者有執行權時才給執行位元。**擁有者不動**（前提是舊資料的 uid 和 portal 的一致）。
- 底下的存放區照它自己的設定；它的目錄本身由 §10.4 管，不在這裡改。封存的整個略過。
- 可以重跑：已經對的只看不改。時間和檔案數量成正比，和資料大小無關。
- 網頁上按下後顯示「修正中」與已處理的數量，直到跑完；可以按停止，已經改的保留。

**安全**：和 §10.4 一樣，這是 root 在使用者寫得到的地方操作。每一步都相對於已開啟的目錄，不跟隨符號連結：
連結本身只改群組，它指向的東西不碰；改權限前先握住該項目的 descriptor，名稱之後被換掉也改不到別的東西。

**工作的生命週期**

```
queued ──claim──> running ──finish(ok)──> done
   │                 │─────finish(有問題)─> failed       （problems 留前 20 筆）
   └─取消─> cancelled <──要求停止後 finish─┘
```

- 一個存放區同時只有一個未結束的工作。
- 執行中的機器每 3 秒回報進度；回應裡帶「要不要停」。
- 機器超過 120 秒沒回報，工作可以被重新領取（同一台重啟後，或另一台）。兩種工作重跑都安全：已搬的不會再搬，已改的不會再改。
- 存放區在工作開始前被封存，工作直接取消。

```
GET/POST /teams/{team}/mounts                    # 掛載點：{nfs_host, nfs_path}；新增、移除限 system admin
DELETE /mounts/{m}
GET    /storages/{s}                             # 多一個 mount_path：涵蓋它的掛載點，沒有是 null
GET    /volumes/{v}/jobs                         # 最近 10 筆，新的在前；附 now 與 stale_after 供畫面判斷
POST   /volumes/{v}/jobs                         # {kind: "repair"} 或 {kind: "import", source, mode?: contents|folder}；已有未結束的工作回 409
DELETE /jobs/{j}                                 # 等待中：取消；執行中：要求停止

POST   /sync/v1/jobs/claim                       # 機器領下一個工作（team token）；沒有回 204
POST   /sync/v1/jobs/{j}/progress                # {scanned, changed} → {cancel}
POST   /sync/v1/jobs/{j}/finish                  # {ok, scanned, changed, problems, message}
```

```sql
CREATE TABLE volume_jobs (
  id          INTEGER PRIMARY KEY,
  team_id     INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  volume_id   INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
  kind        TEXT NOT NULL CHECK (kind IN ('import','repair')),
  source      TEXT,                        -- import：舊資料夾在 NAS 上的絕對路徑
  mode        TEXT CHECK (mode IN ('contents','folder')),
  status      TEXT NOT NULL DEFAULT 'queued'
              CHECK (status IN ('queued','running','done','failed','cancelled')),
  cancel_requested INTEGER NOT NULL DEFAULT 0,
  scanned     INTEGER NOT NULL DEFAULT 0,  -- 看過的項目數
  changed     INTEGER NOT NULL DEFAULT 0,  -- 搬了或改了的項目數
  problems    TEXT NOT NULL DEFAULT '[]',  -- JSON：前幾個問題
  message     TEXT NOT NULL DEFAULT '',
  created_by  INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  worker_token_id INTEGER REFERENCES machine_tokens(id) ON DELETE SET NULL,
  created_at  INTEGER NOT NULL,
  started_at  INTEGER,
  heartbeat_at INTEGER,                    -- 機器最後一次回報
  finished_at INTEGER,
  owner_uid   INTEGER,                     -- 匯入：舊資料夾必須屬於這個 uid；team admin 申請的是 NULL
  CHECK ((kind = 'import') = (source IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX volume_jobs_open ON volume_jobs(volume_id) WHERE status IN ('queued','running');

CREATE TABLE mount_points (                -- 掛載點；和 storage 沒有外鍵關係
  id       INTEGER PRIMARY KEY,
  team_id  INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  nfs_host TEXT NOT NULL,
  nfs_path TEXT NOT NULL,
  UNIQUE (team_id, nfs_host, nfs_path)
) STRICT;
```

**同時做多個工作（v0.19）**：一台機器同時做好幾個工作，匯入不會排在修正權限後面。

- 機器領工作時（`POST /sync/v1/jobs/claim`）帶 `{running: [手上的工作 id], imports_only}`：手上的不會再發一次；同一台機器名下「執行中」卻不在清單裡的，代表機器重啟時丟了，會重新發給它。
- 排隊的工作裡**匯入優先**（它只是 rename，幾秒就完）；修正權限同時最多 `[jobs] parallel` 個（預設 4），滿了之後機器只領匯入。
- **一個修正權限用多條執行緒掃**（`[jobs] repair_threads`，預設 8）：時間都花在等 NAS 回應，不是花在這台機器的 CPU，所以執行緒數可以多於核心數。待掃的資料夾放在一個共用的堆疊裡（先深後廣），只記「父資料夾 + 名稱」而不是先開好，所以一個資料夾底下有十萬個子資料夾也不會佔十萬個 file descriptor。規則和單執行緒時完全一樣，仍然不跟隨 symlink。
- 每個存放區同時仍然只有一個工作，所以兩個工作不會改同一個存放區。

**只處理有變動的目錄、同時做多種工作（v0.21）**

- 工作程式在自己的執行緒上用長輪詢等存放區清單。清單一變，只處理條目有變的存放區（新的、改了權限或群組的、改了路徑的）：變動只會從 portal 來，其他存放區不必再看。全部檢查只在程式啟動時和每天一次做；沒做成的（掛載點沒掛上、出錯）一分鐘後重試。
- 新的工作種類：`rename`、`remove`、`archive`、`restore`（瞬間完成，和 `import` 一樣優先、不佔名額）、`measure`、`purge`（要掃整個目錄，和 `repair` 一樣算在 `[jobs] parallel` 的名額裡）。
- **佈局鎖**：搬動或刪除存放區目錄的工作，從開始到 portal 收到結果為止都握著一把鎖；工作程式建立目錄時也要拿這把鎖，並在拿到之後重抓一次最新清單。否則它手上還是舊清單時，會把剛被搬走的目錄又建回來。
- 做完一半斷掉也安全：重跑時來源不在、目的地已經在，就當作已經做完。

### 10.9 瀏覽與規模

專案可能成千上萬，所以沒有任何畫面或 API 一次交出整棵樹。一般使用者的入口是側邊欄的「存放區」，像檔案總管一樣一次看一層。

- **一層一頁**：列出 storage 第一層或某個存放區的直接下層，一頁 50 筆（最多 200），照名稱排序；每筆帶群組名稱、我的有效權限、下層數量、是否釘選。
- **搜尋**：給了 `q` 就改成搜尋 `parent` 底下所有層（沒給 `parent` 是整個 storage），比對名稱、路徑、群組的 id 與名稱，不分大小寫。`mine=1` 只留我所屬群組（成員、owner 或 admin）的。
- **存放區頁**：路徑列（storage 與上面每一層）取代整棵樹；內容、權限與設定、匯入與修正權限、封存各一個分頁，後三個只有管理它的人看得到。
- **進不去的就看不到裡面**（v0.39）：和節點、檔案瀏覽器（§10.10）一樣。
  - 「其他人：無」的存放區，除了它專案群組的成員、owner、admin，其他人只看得到名稱（`enters: false`，下層數量給 0）。點不進去；它的頁面、下層清單和工作紀錄都回 403，也不能釘選。
  - 它底下的每一層，在清單、搜尋、群組頁裡都不出現，直接開回 404。
  - 例外：自己所屬群組的存放區照樣看得到，即使上層是後來才關起來的。
  - team admin 與審核員（看得到全部群組的人）不受限制。
  - **看不到的專案不寫名字**（v0.42）：私密專案群組的存放區，在看不到這個群組的人（§2.9）面前，專案群組欄寫「其他專案」；API 不給它的群組 id 與名稱（`group_hidden: true`），用它的名稱搜尋也找不到。存放區自己的名稱照舊顯示。
- **總覽只放和我有關的**：我所屬群組的存放區，加上我**釘選**的（別人的公開資料集之類）。釘選存在伺服器，跟著帳號。數量跟著自己參與的專案走，不隨全站成長。
- **建立**：走到要放的那一層按「在這裡建立」；從專案群組頁按「建立存放區」會帶著那個群組去選位置。不再有列出所有位置的下拉。帶著專案群組或草稿選位置時，別的群組的「其他人：無」存放區裡不出現這個按鈕，因為專案成員走不到（§10.2「必須走得到」）；帶著子群組時，上層群組的存放區裡照常出現（v0.42，§2.12）。移動存放區（v0.40，§10.4）也是這樣走，按鈕是「移到這裡」。
- **索引**：`volumes(parent_id)`、`volumes(group_id)`。給節點的清單產生時間與存放區數量成正比（v0.15 前是平方）。實測 1 萬個專案（3 萬個存放區、1 萬個群組）：建立一個 7 ms，資料庫 8 MB。
- **還沒做**：team 的任何異動都讓每台機器重新下載整份清單並巡過每個目錄。上萬個存放區時要改成只處理變動的部分。

```
GET    /storages/{s}/volumes?parent=&q=&mine=1&archived=1&limit=&offset=
                                                 # {items, total, limit, offset}；item 是存放區加上 group、group_label、access、enters、child_count、pinned
GET    /volumes/{v}                              # 同上的欄位，加上 storage 與 crumbs（上面每一層的 id、name）；不再附帶下層清單
GET    /storages/{s}                             # 加上 volume_count、archived_count；不再附帶所有存放區
PUT/DELETE /volumes/{v}/pin                      # 釘選到自己的總覽／取消
GET    /me/volumes                               # 我所屬群組的存放區與我釘選的
GET    /teams/{team}/groups?mine=1               # 只列我是成員、owner 或 admin 的群組
```

### 10.10 檔案瀏覽器

側邊欄的「檔案」從掛載點開始，一次一個資料夾，列出 NAS 上實際的資料夾與檔案：名稱、類型、擁有者、群組、權限、大小、修改時間。只列出，不讀內容、不下載、不改任何東西。

- **納管區與未納管區**：路徑在某個 storage 裡面就是納管區，資料夾若是存放區會標出來（附群組，連到存放區頁），其餘是一般資料夾與檔案。storage 以外是未納管區：只能看，storage 的根目錄會標成 Managed Storage。
- **看得到什麼和在節點上一樣**：portal 把提問者的 uid 與所屬 group 的 gid 交給執行工作的機器；機器從掛載點往下，每一層都要有搜尋權、目標資料夾要有讀取權，照核心的規則用權限位元判斷（擁有者看 owner 位元，否則群組成員看 group 位元，否則 other）。team admin 不受限制。只看權限位元：NAS 上額外的 ACL 不會被算進去。
- **匯入**：未納管區裡擁有者是自己的資料夾（team admin：任何資料夾）旁邊有「匯入」，條件是這個掛載點涵蓋某個 storage。目的地選自己管理的存放區，或當場新建一個（選開放的分類、群組、名稱，預設用資料夾名稱）。可以勾「搬完接著修正權限」：匯入成功後自動排一個修正權限的工作。規則與執行方式同 §10.8。
- **即時**：portal 沒有掛載也沒有 root，問題交給 `portal-agent jobs`。它另開一條執行緒，用一個保持開啟的請求等問題（最多 25 秒一輪），一有人問立刻回答，不受正在跑的工作影響。實測一次列出約 10 ms（本機）。超過 60 秒沒有機器在等就直接回報離線；問了 12 秒沒回答算逾時。
- **上限**：一次最多描述 1000 個項目（資料夾在前，再照名稱），其餘只回報總數。符號連結只顯示、不跟隨。

```
GET    /mounts/{m}/files?path=                   # path 相對於掛載點。回 {mount, path, nfs_path, zone: managed|unmanaged, storage, volume, covered,
                                                 #   entries: [{name, kind: dir|file|link|other, size, mtime, uid, gid, mode, owner, group, volume?, storage?}],
                                                 #   total, truncated, me: {uid, admin}, code?, message?}
                                                 #   code：denied | not_found | not_a_directory | not_mounted | failed；沒有機器回應是 503（offline / timeout）
GET    /storages/{s}/volumes?open=1              # 只列可以建專案存放區的位置（分類），給「匯入到新存放區」選
POST   /volumes/{v}/jobs                         # import 多一個 then_repair: true
POST   /sync/v1/files/claim?wait=25              # 機器等一個要列的資料夾（team token）；沒有回 204
POST   /sync/v1/files/{id}                       # 機器的回答：{entries, total} 或 {code, message}
```

### 10.11 Quota：每個人與每個專案的空間上限

每個掛載點背後是一個 ZFS dataset（例：`MainPool/DS`）。portal 記錄每個人、每個專案在這個 dataset 上可以用多少；執行工作的機器把它設到 NAS 上，並把用量讀回來。

- **對應到 ZFS**：每個人是 `userquota@<uid>`（照檔案擁有者算），每個專案是 `groupquota@<gid>`（照檔案的群組算；存放區裡的檔案群組一律是專案群組，所以群組用量就是專案用量）。個人的 user group 不另外設。
- **範圍是整個 dataset**，不是只有 storage：同一個 dataset 裡 storage 以外的舊資料也算在內。要對某一個資料夾設上限做不到，除非它自己是一個 dataset。
- **預設值每個掛載點各一份**：每人預設上限、每個專案群組預設上限，`NULL` 是不限；新建的掛載點兩者都不限。例：`/mnt/PoolA/DS` 每人 200 GB，`/mnt/PoolB/DS` 不限、只對個別專案或個人設。個別的人或專案可以有自己的上限（含「不限」），沒有就照預設。新使用者、新專案自動照預設。
- **三種模式**：`observe`（預設）只讀用量與 NAS 上現有的 quota，不改任何東西；`enforce` 把上限設到 NAS，只改和應有值不同的；`off` 不讀也不設。先用 `observe` 看清楚每個人用多少，再決定上限：已經超過的人一套用就不能寫入，網頁在切換前會提示有幾個人超過。
- **誰設定**：dataset 名稱由 system admin 填（和掛載點一樣）；模式、預設值、個別上限由 team admin 設。team admin 看得到所有人的用量；其他人看得到自己，以及照 §2.9 看得到的群組（v0.24，見下方「用量頁」），總覽上另有一份只有自己和自己所屬專案的。
- **不在 NAS 上裝東西**：quota 沒辦法透過 NFS 設定。`portal-agent jobs` 用 ssh 連到 NAS，以一個只被委派 quota 權限的帳號執行 `zfs get` 與 `zfs set`：`zfs allow -u <帳號> userquota,groupquota,userused,groupused <dataset>`。TrueNAS Core 的 API key 等同 root，所以不用它。這個帳號做不了別的事；委派存在 pool 裡，升級不會掉，SCALE 也適用。agent 設定檔的 `[quota]` 一節填 `ssh_user` 與 `ssh_key`；沒有這一節的機器不碰 quota。
- **同步**：每分鐘問一次 portal；設定有變就立刻同步，否則每 5 分鐘讀一次用量。dataset 名稱與 id 在送上命令列前檢查過（只允許英數與 `_ . : -`）。某一輪失敗時保留上一次的數字，並在頁面上顯示原因。
- **ZFS 的 quota 不是即時的**：每隔幾秒結算，可能超出一點才開始拒絕寫入；使用者在節點上看到的是「超出磁碟配額」。

```
GET    /mounts/{m}/quotas                        # {mount, all, rows: [{kind: user|group, id, name, label, xid, limit, own, used, on_nas}]}
                                                 #   team admin：全部；其他人：自己，與照 §2.9 看得到的群組（私密的只有成員）
GET    /teams/{team}/usage                       # team 的每個掛載點：{mount, all, users, groups}；mount 多了 space: {used, available, snapshots}（v0.24）
                                                 #   users / groups 是 {count, others, used}：看得到幾個、其他人的 user group 幾個、合計位元組；不含列（v0.26 起列分頁取）
GET    /mounts/{m}/usage                         # 同上，一個掛載點（v0.26）
GET    /mounts/{m}/usage/rows                    # ?kind=user|group&q=&others=1&above=&limit=&offset= → {rows, total, limit, offset}；用量多的在前，一頁最多 200（v0.26）
GET    /groups/{g}/usage                         # 這個群組在每個有計入它的掛載點上：[{mount, row}]；看得到這個群組的人都能看（v0.26）
PATCH  /mounts/{m}/quotas                        # {dataset?}：system admin；{mode?: off|observe|enforce, user_default?, group_default?}：team admin；位元組，null = 不限
PUT    /mounts/{m}/quotas                        # {kind, id, limit?}：limit 是位元組，null = 這個不限，不給 = 回到預設；team admin
GET    /me/quotas                                # 我在每個有 quota 的掛載點上的用量與上限
GET    /sync/v1/quotas                           # 機器拿應有的狀態：[{mount_id, nfs_host, dataset, enforce, users: [{id, bytes}], groups}]，0 = 不限
POST   /sync/v1/quotas/{m}                       # 機器回報：{rows: [{kind, id, used, quota}], changed, problem, space?}
```

**專案群組自己的上限（v0.19）**：專案的上限依序取：這個掛載點上為它個別設定的 → 專案群組自己的 `quota`（§2.9，預設 1 TiB）→ 掛載點給所有專案的預設。

- 專案群組的 `quota` 是 0（不限）時才會用到掛載點的專案預設。
- ZFS 的 group quota 是每個 dataset 各算各的，所以「1 TiB」是指每個掛載點上各 1 TiB。
- 升級時既有的專案群組都設成 1 TiB；掛載點在 `observe` 時只是顯示，切到 `enforce` 之前先在 Quota 頁看有沒有已經超過的。

**每個掛載點自己決定算什麼；user group 100 GiB（v0.21）**

- 掛載點的 quota 設定多了三個開關，各自獨立：**計入每個人**（ZFS userquota，每個 uid 擁有的檔案）、**計入專案群組**（groupquota，上限照專案群組自己的設定）、**計入 user group**（groupquota，每個人自己的群組）。沒有計入的，portal 不讀也不設，NAS 上原本的設定不動。team admin 在 Quota 頁改。
- ZFS 的 group quota 算的是整個 dataset 裡帶這個 gid 的所有檔案；user group 的 gid 就是使用者的主要群組，所以 home 與舊資料夾也會算進去。只放 home 的 dataset 通常只計入每個人；只放 managed storage 的 dataset 計入專案群組與 user group。portal 不知道哪個 dataset 放什麼，這是設定。
- **user group 的上限預設 100 GiB**：每個使用者建立時（不論是手動、註冊或匯入）資料庫就給他的 user group 100 GiB。**只有 team admin 能改**（群組頁），使用者自己不能，避免有人設成不限撐爆 NAS。
- 專案群組的預設維持 **1 TiB**（建立與審核時預填 1 TB）。

**用量頁與整個 dataset 的用量（v0.24）**

- **在哪裡**：側邊欄每個 team 底下有「專案群組」與「用量與 Quota」兩個子項目，也是 team 頁的分頁。team 不多於三個時每個都展開，否則只展開正在看的那個。
- **列什麼**：依掛載點分開。掛載點那一行的右側是整個 dataset 的已用、總量（已用＋剩餘）、剩餘與其中快照佔的部分（v0.25 起和位址同一行）；下面是每個人（有計入每個人時）與每個群組的用量與上限，用量多的在前。沒有 dataset 或 quota 關閉的掛載點也列出來，註明讀不到用量。
- **誰看得到哪些**：
  - 群組照 §2.9 群組清單的規則：私密的只有成員與管理、審核群組的人看得到。
  - 其他人的 user group 預設收起來，勾選才顯示；自己的一直顯示。
  - 每個人的用量：team admin 看得到全部，其他人只看得到自己。
  - 整個 dataset 的數字大家都看得到。
- **其餘的部分**：team admin 另外看得到列出的合計，以及 dataset 已用扣掉快照與合計後的其餘部分。其餘是不屬於任何列出的 uid / gid 的檔案，例如 root 或已經不在 portal 的舊 gid。
- **成本**：
  - 頁面讀的是資料庫裡上一次回報的數字，不碰 NAS，多少人開都一樣。
  - 回報本身是 `zfs get userused@… / groupused@…`：ZFS 隨時為每個 uid / gid 記著用量，讀取不掃檔案，幾百個 id 一次 ssh 就讀完。
  - 整個 dataset 是 `zfs get used,available,usedbysnapshots`，一般屬性，不需要額外委派；每 5 分鐘每個 dataset 多一次 ssh。
  - 回報新增 `space`；舊版 agent 不送它時保留上一次的數字。

**分頁、收合與專案頁（v0.26）**

- **分頁**：用量頁不再一次載入所有列。先拿每個掛載點的摘要（看得到的數量與合計），列表一頁 50 列、用量多的在前，用「上一頁／下一頁」翻。超過 10 個時有搜尋框，可以找名稱，或直接打 uid / gid。其他人的 user group 勾選後才列出，在伺服器端篩選。專案再多，一次送出的也只有一頁。
- **收合**：每個掛載點都可以按標題收合，收合後只留下位址與整個 dataset 的用量。收合狀態記在這個瀏覽器（localStorage），收合的掛載點不會去載入列。
- **合計**：「列出的合計」與「其餘的部分」改由伺服器在摘要裡算好。
- **Quota 設定頁**同樣分頁。切到「套用」前，「有幾個已經超過預設上限」改由伺服器數（`above`），不必把所有列拿到瀏覽器。
- **專案頁**：專案群組（與 user group）的頁面多了「用量與 Quota」：每個有計入它的掛載點一列，寫出用量、上限、上限從哪裡來（這個掛載點個別設定、專案的容量上限，或掛載點的預設）與回報時間。
- **成本**：每次請求仍然在伺服器上從資料庫算出整份清單再切出一頁；幾千個群組是幾毫秒的事，傳給瀏覽器與畫出來的只有一頁。

---

## 11. 資源：運算節點的伺服器與 GPU（v0.27，v0.28 改成佔用，v0.29 網頁改成卡片，v0.31 team-everyone 改成群組，v0.33 改成計畫）

運算節點上有兩種資源：**伺服器**（能不能登入）與 **GPU**（開容器時看不看得到）。兩者都由「計畫」決定：一個 group（專案群組、個人的 user group 或 team-everyone）有好幾個計畫，每個計畫是幾台伺服器與上面的幾張 GPU、一段時間（或不設結束）；group 現在有的，就是它所有進行中的計畫合起來。身分（§2.11）再檢查一次。portal 不碰容器：它把規則交給節點上的 `portal-agent`，agent 算出「現在每個人能用哪些 GPU」寫成本機檔案，由啟動容器的程式（code-server-hub）讀取並決定何時重啟容器；誰能登入哪台則隨帳號快照（§2.8）送到節點。

### 11.1 節點、GPU 與誰拿得到

- **節點就是一個 machine token**（§6.1）：每台節點本來就有自己的 token，以主機名稱命名。token 第一次回報時建立節點（`nodes`），節點屬於 token 的 team。它歸哪個身分是 org 層的設定（§2.11）。
- **新節點先給 team-everyone**（v0.28）：第一次回報時，team 的 team-everyone（不變量 10）有一個不設結束的計畫：它的伺服器與當時回報的所有 GPU，等於以前的預設 `shared`。要只給特定的人，就編輯 team-everyone 的計畫拿掉那些 GPU，或結束它（§11.2）。之後才出現的 GPU（例如換卡）沒有人佔用，要另外分配。v0.32 起每個 team 建立時就有 team-everyone；沒有的（更早的 team 還沒指定）新節點沒有人佔用，要有人分配才能登入。
- **同一台機器重新安裝**：新的 token 回報的主機名稱和 team 裡某個節點相同時，沿用那個節點（換上新 token），身分與計畫都保留。
- **新機器先回報、再同步**：`portal-agent report` 只回報主機名稱與 GPU，不同步任何東西。節點出現在 portal 之後，可以先設定身分、調整計畫，再開始同步帳號，誰都不會在設好之前登入。
- **主機列表**：team 的「主機」分頁列出所有節點與各自的 docker / sudo（§2.8）。
- **agent 回報**（`POST /sync/v1/node`）：`portal-agent follow` 回報主機名稱與 `nvidia-smi` 看到的 GPU（UUID、編號、型號、記憶體）。有變化才送，另外每小時送一次當作心跳。`nvidia-smi` 失敗時不送，免得被當成一台沒有 GPU 的節點。
- **GPU 以 UUID 認**：編號在重開機或換卡之後可能變，UUID 不會。網頁顯示編號。回報裡不見了的 GPU 標成「不在」，歷史計畫保留。
- **誰拿得到**（雙重檢查）：
  - **登入節點**：是某個進行中、伺服器裡有這台的計畫的持有者成員（勾了這台的 GPU 就一定勾了這台），**而且**符合節點的身分。
  - **容器裡看到某張 GPU**：是某個進行中、有那張 GPU 的計畫的持有者成員，**而且**符合那張 GPU 的身分（自己的，或跟著節點）。
  - 持有者的成員：個人的 user group 就是那個人；其他 group 是它的成員，team-everyone 因此就是 team 裡每個人。
  - 被鎖定的 user 什麼都沒有。不能登入的人帳號照樣同步，只是在那台被鎖住。
- **身分**（§2.11）：節點可以屬於一個身分，底下的 GPU 預設跟著它；單張 GPU 也可以另外指定。
- **看得到什麼**：節點與 GPU 照身分顯示，不符合身分的人看不到，team admin 也一樣（org admin 看得到全部）。一個計畫只要看得到其中一部分就會顯示，只列看得到的伺服器與 GPU；只登入的伺服器，要符合節點的身分。
- **取代節點的模式**（v0.28）：原本每台節點的 `shared`／`mixed`／`reserved` 拿掉。遷移時 `shared` 與 `mixed` 變成 team-everyone 不設結束地佔用伺服器與全部 GPU，`reserved` 只佔伺服器；誰拿得到什麼都和遷移前一樣，容器不會因此重啟。
- **誰能改身分**（節點的身分、單張 GPU 的身分）：org admin，以及節點所屬 team 裡有那個身分的 team admin。
  - 單張 GPU：team admin 要有這張 GPU 目前的身分；沒有身分的 GPU，那個 team 的 team admin 都可以改。
  - 節點的身分：team admin 要看得到這台節點上的每一張 GPU，因為改了會影響全部。
  - 改身分時，team admin 只能改成自己有的身分，或改成不限。改成自己沒有的身分，等於把它交給自己不在的身分，之後看不到也改不回來，這要由 org admin 做。
  - 型號、記憶體、UUID 是 agent 回報的，不能改。
  - 每次修改都記 audit。

### 11.2 計畫：申請、編輯與分配（v0.33）

- **一個計畫**：「持有者、名稱／用途、開始（預設現在）、結束（預設兩天後，可以不設結束）、哪幾台伺服器、上面哪幾張 GPU」。勾 GPU 就一併有它的伺服器；伺服器沒勾任何 GPU 就是只登入。一個持有者可以有好幾個計畫，**它現在有的就是所有進行中的計畫合起來**。
- **持有者**是一個 group，規則都一樣：它的管理者（owner、admin、team admin）與被給了「申請計畫」的成員（§3）新增、編輯、撤回、結束，審核的人也可以，而且直接生效。常見的有三種：
  - **專案群組**。
  - **個人的 user group**：給單一使用者自己用。本人可以申請；審核的人在使用者頁或他的 user group 頁分配。
  - **team-everyone**（不變量 10）：建 team 時一起建立的特殊群組，team 裡每個人都在裡面。它的計畫就是大家共用的資源；要讓某張 GPU 只給特定專案，先編輯 team-everyone 的計畫拿掉那張。owner 是 root、沒有 admin，所以是 team admin 與審核的人在管。
- **新增**：申請人必須符合那些 GPU（只登入的伺服器：節點）的身分。可以從現在開始，也可以排在之後；開始時間早於現在 10 分鐘以內當作現在。送出時照 team 的**申請規則**判斷（下面）。**不設結束任何人都可以申請**：天數那一項兩邊都不算，所以不會因為太長被拒絕，也不會自動核准。
  - 計畫記下**申請人**（`requested_by`，送出的帳號）。同一個專案的計畫可以有不同的申請人；誰能用照持有者，申請人只用在申請規則的「申請人名下 GPU」。
- **審核的人直接生效**：有 `gpus.approve` 的人新增或編輯任何計畫都當場生效，不受申請規則限制。
  - 服務用的 GPU 就這樣給：在節點上跑的服務（例如用 docker 跑的 ASR、TTS）歸一個專案（例如 lab-admin），先從 team-everyone 的計畫拿掉那幾張，再給那個專案一個不設結束的計畫。
  - 不設結束在資料庫裡存成 9999-12-31 23:59:59 UTC（`end_at` = 253402300799）：重疊檢查、提醒、各版 agent 都把它當成不會到的結束時間；API 上是 `null`。
- **編輯**：計畫在原地修改。
  - 還在等審核的：直接改，改完重新照申請規則判斷。
  - 已核准的：**縮小立即生效**（提早結束、拿掉伺服器或 GPU、延後開始，以及改標籤）；**放大照申請規則判斷**（加伺服器或 GPU、延後結束、提早開始）：被拒絕就什麼都不存，計畫不變；否則存成一筆變更（`change_of` 指向計畫，內容是改完的整個計畫），自動核准的當場取代計畫，要審核的**審核前照原本的計畫**；核准時變更取代計畫的內容，退回時計畫不變。再編輯一次會取代還在等的變更。
  - 不管誰改，計畫都算在原本的申請人名下。
  - 已經開始的計畫，開始時間不能改。看不到的部分（不符合身分的伺服器或 GPU）編輯時保留原樣。
  - 名稱／用途隨時可以改，直接生效。
- **重疊**：只看 GPU；伺服器大家本來就一起登入，不算。同一張 GPU 在重疊的時段可以有好幾個持有者：GPU 技術上沒有排他性，但通常會需要，所以交給審核的人決定。
  - 編輯視窗即時列出會重疊的計畫（哪個持有者、哪幾張、哪段時間）；待辦裡每筆計畫與變更也列出重疊與持有者的人數。
  - 核准就是讓它們一起用，不會拿走別人的。
  - **申請規則怎麼看重疊**：只看別的持有者已核准的計畫（等審核的不算），和 team-everyone 重疊也算。不然專案有 GPU 3 時，有人申請短期的 GPU 3 剛好符合門檻，就會自己通過、干擾原本的專案。
- **申請規則**（v0.34，`teams.gpu_rules`）：team admin 在「伺服器與 GPU」分頁勾選。每一項是這次申請的某個數字對一個上限；有些項目只有勾或不勾（上限 0）。
  - 判斷的順序：
    1. 任一項勾選的**拒絕條件**超過上限：直接拒絕，什麼都不存。
    2. 否則勾選的**自動核准條件**全部在上限內（至少勾一項）：自動核准。
    3. 否則等審核。
  - 拒絕條件：天數超過 N 天；申請給個人（user group）；和別人不可共用的計畫重疊；GPU 超過 N 張；申請人名下 GPU 超過 N 張。
  - 自動核准條件：天數不超過 N 天；GPU 不超過 N 張；申請人名下 GPU 不超過 N 張；不和別人已核准的計畫重疊；不含需審核的 GPU。
  - **天數**從現在算起（已經開始的計畫延後結束，看的是剩下的時間）。不設結束的天數兩邊都不算：不會因此被拒絕，也不會自動核准。
  - **申請人名下 GPU**：這次的 GPU，加上申請人在同一段時間（和這次重疊）其他已核准的計畫的 GPU，同一張只算一次。這是為了擋「開很多個小計畫、每個都剛好符合自動核准」：每個人不經審核能拿到的總數有上限。同一個專案的不同申請人各自計算。
  - 新的計畫、等審核的計畫被修改、已核准的計畫放大，都照申請規則判斷；縮小與審核的人做的不判斷。
  - **送出前就知道**：計畫視窗填的時候，server 用同一段判斷試算（`POST …/check`，不存任何東西），視窗最下面即時寫出會自動核准、要等審核（缺哪一項），還是會被拒絕（超過哪一項）；會被拒絕時送出鈕不能按。真的送出時再判斷一次，被拒絕的回 409 並列出超過的項目。
  - 遷移 0032 照原本的設定換成等價的項目：「最長幾天」變成「天數超過 N 天」，有自動核准門檻的變成「天數不超過、GPU 不超過、不和別人已核准的計畫重疊」。新 team 預設是天數超過 14 天、不自動核准。
- **標籤**（v0.34）：申請規則數的東西可以帶標籤。標籤是寫在程式裡的一份清單（`portal-core` 的 `tag::TAGS`），每個標籤寫明貼在什麼上、誰能貼、是什麼意思；資料上是各自的 JSON 陣列（`gpus.tags`、`gpu_requests.tags`）。網頁照 server 給的清單顯示，之後加標籤只要在清單加一筆（要讓規則用，再加一個項目）。目前有兩個：
  - **可共用**（`shareable`，計畫）：持有者的管理者在計畫視窗勾選，預設不勾。別人申請和它同時段、同一張 GPU 時，「和別人不可共用的計畫重疊」不算它，所以照其他條件判斷（通常是等審核），而不是直接拒絕。只在別人申請時有用；審核的人直接新增的計畫不受申請規則限制。改這個標籤當場生效。
  - **需審核**（`require-review`，GPU）：能改 GPU 設定的人在伺服器的「身分與標籤」視窗勾選。申請含這張 GPU 時「不含需審核的 GPU」不成立，一定要有人審核。
- **狀態**：待審 → 已核准（還沒開始，網頁上叫「已排定」）→ 進行中 → 已結束；另外有退回、撤回（待審時）、提前結束（由持有者的管理者或審核的人）。開始與結束是時間到了自動發生，不用有人操作；資料庫只存「已核准」，進行中、已結束由時間算出。變更另外有自己的待審／退回。
- **登入跟著時間變**：計畫開始或結束時，誰能登入跟著變。server 每分鐘把剛開始或剛結束的計畫記下（`started_seen`、`ended_seen`），帶動 team 的 serial，節點下一次同步就更新鎖定狀態。
- **審核**：權限 `gpus.approve`（§3.1）。team admin 預設有，也可以綁給審核員或另外建的角色。審核的人要看得到整個計畫或變更（符合所有伺服器與 GPU 的身分）才能決定。
- **同一個持有者的成員共用**這些伺服器與 GPU，專案裡怎麼分由他們自己協調。
- **刪專案群組**：還有未結束的已核准計畫時拒絕（§2.5）。
- **v0.33 以前是「佔用」**：一筆佔用只有一台伺服器，不能編輯，只能延長（一筆指向原佔用、只有新結束時間的申請）、收回 GPU（審核的人；已開始的拆成兩筆）、釋出。遷移 0030 把每筆佔用變成只有那台伺服器的計畫，延長申請變成變更（開始、伺服器、GPU 照原佔用，結束是申請的時間）；誰能用什麼都不變。

### 11.3 節點上：portal-agent 與 code-server-hub

portal 給節點的不是「現在每個人有什麼」，而是**規則與資料**（`AccessPlan`，`GET /sync/v1/access`）：

- 這個 team 所有沒鎖定的 user，以及被鎖定的 user；
- 會用到的身分，各自的成員（username）與成員資格的到期時間；
- 模式固定是 `reserved`（每張 GPU 都照計畫給，各版 agent 都這樣讀）；每張 GPU 的 UUID、編號與身分；
- 還沒結束、在這台有 GPU 的已核准計畫：這台上的那幾張 GPU（計畫在其他伺服器上的 GPU 歸那幾台）、開始、結束、持有者的成員；
- team 的掛載點與各自的身分（§2.11）。

「某個時間點每個人拿到哪些 GPU」的計算寫在 `portal-types`（`AccessPlan::gpus_at`），portal 的網頁與節點上的 agent 用的是同一份程式。

```
某人 u 在時間 t 拿到的 GPU：
  進行中計畫的 GPU：t 在時段內、u 是持有者的成員、u 符合那張 GPU 的身分
  被鎖定的 user：沒有
某人 u 能不能登入節點 n（帳號快照的 machines[n].only，server 算）：
  t 時有伺服器裡包含 n 的進行中計畫、u 是持有者的成員、u 符合節點的身分
  能登入的是 team 裡每個 user（例如 team-everyone 佔著、節點又沒有身分）：不送 only，意思相同
```

**portal-agent**（`follow`，節點上本來就在跑的同步服務）：

- 每次長輪詢（最多 25 秒）之後：必要時回報節點、`If-None-Match` 拉 plan（沒變是 304）、用最後一份 plan 算出「現在」，有變化才原子改寫兩個檔案。所以計畫在開始與結束後半分鐘內生效。`/sync/v1/watch` 多了 `access` 參數，plan 一變長輪詢就醒。
- plan 存在 agent 的狀態目錄，**portal 連不上時照樣用最後一份算**：已核准的計畫照樣準時開始與結束，新的核准要等連上之後。
- `portal-agent sync`（每 15 分鐘的保險）也會做一次。
- agent 不碰容器。

**`/var/lib/account-agent/gpus.json`**（只有 root 讀得到）：

```
{"version": 3,
 "users": {"alice": ["0", "1"], "bob": [], …},
 "gpus": [{"index": 0, "uuid": "GPU-…"}, …]}
```

- 列出 team 所有 user；被鎖定的是空的；不在名單上的 user 不歸 portal 管（例如節點本機帳號）。
- GPU 用這台節點上的**編號**，另附編號與 UUID 對照表。
- plan 裡沒有任何 GPU 時（節點沒有 GPU，或還沒能回報）不寫這個檔：全部人空清單等於把 GPU 收走。
- `version` 每次內容改變加一。

**code-server-hub**：用它原本就有的掛鉤（`/etc/code-server-hub/conf_gpu.py`），不用改 hub 的程式。portal 版的 `conf_gpu.py`（repo 的 `deploy/code-server-hub-conf_gpu.py`，portal 以 `/install/code-server-hub/conf_gpu.py` 提供）：

- `get_gpus(user)`：讀 `gpus.json`。名單上的人照檔案；不在名單上的人照原本的 `util/gpuuser.json` 或全部；還沒有檔案時用 hub 的 mirror，再不然照原本的。
- **GPU 名稱照節點的 NVIDIA CDI spec**：較新的 `nvidia-ctk` 用編號命名，舊版（例如 1.13）只用 UUID；`conf_gpu.py` 讀 hub 的 `nvidia-cdi.json`，有編號用編號、否則用 UUID。所以 team-everyone 的計畫給的就是原本 `"all"` 給的那幾張，接手時不會有容器被判定「GPU 被收走」而重啟。
- `watch_gpus(hub)`：每 2 秒看一次檔案，變了就交給 `cshub-policy-watch`（`hub.snapshot`），由它重算、照 `restart_policy` 重啟。
- `restart_policy`（v0.33 起）：**GPU 有任何變動**（多了或少了）以及掛載被收回時，寬限 5 分鐘再重啟（存 checkpoint，hub 會通知使用者）。容器只看得到啟動時給的 GPU，多給的不重啟就一直看不到（以前「只是多了不重啟」，使用者會以為沒拿到）。使用者第一次拿到配置時不重啟。換規則只影響之後的變動：hub 只在配置變化的那一刻判斷。
- **群組也算配置**（v0.38）：容器對應的群組是啟動當下的：hub 的 precreate hook（`podman_idmap_hook.py`）每次啟動都依使用者當時的群組重建 gid map。所以 hub 把容器會對應到的群組也算進配置，只算 `passthrough_ranges` 內的（gid 1000 以上），sudo 這類系統群組不算。`cshub-policy-watch` 每 2 秒看一次 `/etc/group` 與 `/etc/passwd`，內容變了就重算所有人。`restart_policy` 看到 `gids_removed`（被移出）時**立刻**重啟，看到 `gids_added`（加入）時和 GPU 一樣寬限 5 分鐘（§2.9）。舊的配置沒有群組欄位，算成沒變，所以更新 hub 的那一刻不會重啟任何人。
- **安裝**：節點安裝指令（`install/node.sh`）在節點上有 `/etc/code-server-hub`、而且還沒有 `conf_gpu.py` 時放一份，不覆蓋已經有的。hub 只接受 root 擁有、群組與其他人不可寫的設定檔與目錄。

**主機上的 GPU**（v0.33，`portal-agent` 的 `hostgpu`）：容器外也照計畫給，和容器裡一致。

- **做法**：systemd 的裝置規則（cgroup v2）。每個 portal 使用者的 `user-<uid>.slice`（ssh 等登入都在裡面）寫一份 drop-in（`/etc/systemd/system/user-<uid>.slice.d/50-portal-gpu.conf`）：准許 NVIDIA 以外的所有裝置（照 `/proc/devices` 逐一列出），NVIDIA 的只准許他現在有的 GPU（`/dev/nvidia<minor>`，minor 從 `/proc/driver/nvidia/gpus/*/information` 依 UUID 對照），有 GPU 時再加 `/dev/nvidiactl` 與 `nvidia-uvm`。改了就 `systemctl daemon-reload`，連正在登入中的 session 也立即套用。
- **主機上的 JupyterHub**：所有 session 都在 `jupyterhub.service` 一個 cgroup 裡，沒辦法分人給，所以一律沒有 GPU（同樣用 drop-in）。
- **不管的**：root、portal 沒列的本機帳號、容器（容器有自己的規則）、cron 的工作（不在使用者的 slice 裡）。docker 與 sudo 群組本來就等於 root。
- **規則在打開裝置時檢查**：多給的立即可以用；收回時新開的立即被擋。已經打開的不受規則影響，所以 agent 每一輪也看使用者在主機上（他的 slice 或 JupyterHub 裡）的程序**正在用**哪些 GPU：用的是他現在沒有的（被收回，或是限制開始前就開著的），從 agent 第一次看到起 **5 分鐘後**停掉（先通知他的終端機，讓他存 checkpoint）：先 SIGTERM，10 秒後還在就 SIGKILL。寬限期內拿回來或自己停掉就取消。他的登入與其他程式不受影響。
  - **「正在用」看 CUDA context**（v0.36）：CUDA 程式啟動時會打開所有看得到的 GPU，不管算在哪一張（DataLoader 的子程序也繼承）；所以打開的裝置檔只用來找嫌疑，真正算在哪一張以 `nvidia-smi --query-compute-apps` 為準。只有嫌疑存在時才呼叫 `nvidia-smi`；它失敗的那一輪什麼都不開始、不停。v0.36 以前只看「收回」那一刻，限制開始前就開著的程序一直沒人管。
  - **查看**：`portal-agent host-gpus` 列出現在誰在用計畫沒給他的 GPU、哪些程序、什麼時候停，不改任何東西。
- **CUDA 的編號**：CUDA 把能打開的 GPU 從 0 重新編號，和容器裡一樣；`CUDA_VISIBLE_DEVICES` 只能在這幾張裡面挑（用重新編過的號碼或 UUID），拿不到其他張。主機上的 `nvidia-smi` 也只列出能打開的。
- **關掉**：節點設定 `host_gpus = false`，agent 會移除它寫的 drop-in。

**掛載點**：agent 同樣寫 `/var/lib/account-agent/mounts.json`（每個掛載點在本機掛在哪裡，以及每個人能用哪些），見 §2.11；hub 那邊還沒有接上。

### 11.4 網頁、通知與限制

- **伺服器與 GPU 分頁**（側邊欄 team 底下、team 頁的分頁；v0.29 改成卡片）：
  - **每台看得到的伺服器一塊**（照身分）：自己的身分（預設身分不標）、**你能不能登入**、GPU 型號與張數、最後回報。
  - **GPU 卡片兩欄排列**：每張標出現在有它的專案（到何時）、「共用：大家都能用」（team-everyone）或沒有人佔用；你的容器現在看得到的標「你拿得到」；接下來的計畫（含待審）也標出來。專案看不到時寫「其他專案」。
  - **點卡片**（v0.33）：開一個視窗，列出現在使用中與接下來的計畫（誰、什麼時候、用途），下面「申請使用」：選你自己（個人的 user group）、你是 owner／admin 的專案，或你可以申請計畫的專案，開一個已選好那台伺服器與那張 GPU 的新計畫。只是成員的專案標明要請 owner 或 admin 申請。審核的人可以選任何專案或 team-everyone，按下去就是分配。
  - **收合的「未來 14 天與所有計畫」**：時間軸（每張 GPU 一列，重疊的計畫疊成好幾條，實線已核准、虛線待審、淺色是 team-everyone）與有這台的所有計畫；審核的人在這裡編輯、結束、核准或退回。
  - 伺服器的「身分與標籤」視窗一次改伺服器與各張 GPU 的身分，以及 GPU 的標籤（org admin 與符合身分的 team admin）；GPU 卡片標出它的標籤。
  - team admin 在這一頁勾選申請規則（v0.34）：兩欄，拒絕條件與自動核准條件，有上限的項目旁邊填數字。
- **team-everyone**：群組列表與群組頁標「team-everyone：所有人」，owner 寫 root；成員一欄寫 team 裡每個人、不能加減（展開才列出名單）；沒有 admin 與 owner 的設定，也沒有刪除。team admin 可以改顯示名稱、gid、可見度、容量上限與說明（v0.32；v0.31 是在 team 設定裡指定）。
- **user group**：成員一欄寫「只有本人」，不能加人（v0.32）。
- **專案頁**與**個人**的「伺服器與 GPU」（v0.33）：最上面是**現在有**的（所有進行中的計畫合起來，每台伺服器與它的 GPU），下面是每個計畫：名稱／用途、伺服器與 GPU、時段、狀態、重疊，以及還在等的變更（變更的內容、提出的人；審核的人在這裡核准或退回，管理者可以撤回變更）。owner 與 admin 可以新增、編輯、撤回、結束；審核的人也可以，而且直接生效。已結束的計畫收在下面。每個計畫寫出申請人。使用者頁（team admin 看）也有一塊，是他個人的 user group 的。
  - 專案頁另有「可以申請計畫」一欄（v0.34）：管理成員的人在這裡把「申請計畫」給成員（§3）。
  - **計畫視窗**（新增與編輯同一個）：名稱／用途、開始（預設現在；已開始的不能改）、結束（預設兩天後；留空是不設結束），下面列出所有伺服器，勾選 = 能登入；勾了的伺服器展開它的 GPU（也可以收合回去），GPU 可以一張都不勾（只登入）或勾幾張，每張標出現在誰在用；伺服器那一列寫目前選了什麼。取消伺服器會一併取消它的 GPU。填的時候即時列出會重疊的計畫。
    - v0.34：每張 GPU 照選的時段上色，被別人**不可共用**的計畫佔用是深紅（深色模式淺紅），被**可共用**的計畫佔用是深橘（深色模式淺橘），並寫出是誰；自己專案已經有的另外註明。可以勾「可共用」。視窗最下面即時寫出送出後的結果（§11.2 申請規則），會被拒絕時送出鈕不能按。
- **待辦**（§2.10）：有 `gpus.approve` 的人看到待審的計畫與變更，各自列出重疊（只限自己看得到整個的）；變更另外列出計畫現在的內容。身分 admin 看到身分申請。
- **通知**（給申請人與持有者的 owner，個人的就是本人；自己做的不通知自己）：計畫或變更被核准、退回；被分配；被別人編輯（`gpu.changed`）或提前結束；結束前一天與一小時（server 每分鐘檢查一次）；已結束；身分申請的結果；身分即將到期（給本人與身分 admin）。通知內容列出每台伺服器與它的 GPU。
- **限制**：GPU 在容器裡照計畫給，主機上也由 agent 照計畫限制（v0.33，§11.3）；docker 群組（§2.8）等於 root，擋不住。登入本身由計畫限制（帳號在不能登入的節點上被鎖住）。

```
GET    /teams/{team}/nodes                       # 看得到的節點：{nodes: [{id, hostname, seen_at, identity, may_edit,
                                                 #   gpus: [{id, uuid, index, model, memory_mb, present, identity, own_identity, may_edit, tags}]}],
                                                 #   rules: {reject: {項目: 上限}, accept: {…}}, rule_items: {reject: [項目], accept: [項目]},
                                                 #   tags: [{name, on: plan|gpu, set_by: holder|admin, label: {zh, en}, about: {zh, en}}]}（v0.34）
PATCH  /nodes/{n}                                # {identity}：org admin，或看得到整台節點的 team admin（§11.1）
PATCH  /gpus/{g}                                 # {identity?, tags?}：org admin，或有這張 GPU 身分的 team admin；identity null = 跟著節點
GET    /nodes/{n}/schedule?from=&to=             # {from, to, plans: [...], now: {username: [uuid]}, you: {username, login, gpus: [uuid]} | null}：
                                                 #   預設現在起 14 天；看得到的。you 是看的人自己在這個 team 的 user 現在能不能登入、拿到哪些 GPU，沒有 user 是 null
PUT    /teams/{team}/gpu-settings                # 申請規則（v0.34）：{reject: {days: 28, personal: 0, unshared_conflicts: 0, gpus, requester_gpus},
                                                 #   accept: {days, gpus, requester_gpus, conflicts: 0, review_gpus: 0}}，只列勾選的：team admin
GET    /groups/{g}/plans                         # 專案或個人的計畫（v0.33）：[{id, holder, servers: [{id, hostname}],
                                                 #   gpus: [{id, node, hostname, index}]（只列看得到的；伺服器沒有 GPU = 只登入）,
                                                 #   start_at, end_at（null：不設結束）, purpose, tags, status, reason, requested_by,
                                                 #   state: pending|scheduled|active|ended|rejected|withdrawn|released,
                                                 #   change: 還在等的變更（同樣的格式）| null,
                                                 #   overlaps: [{id, holder, gpus: [{hostname, index}], people, start_at, end_at, state}]}]
                                                 #   holder: {kind: group, id, label, personal, everyone} | {kind: hidden}（everyone：team 的 team-everyone，只影響顯示）
                                                 #   變更本身多了 change_of（計畫的 id），待辦裡另附 plan（計畫現在的內容）
POST   /groups/{g}/plans                         # {servers: [id], gpus: [id], start_at, end_at?, purpose, tags?}：GPU 的伺服器自動帶入；
                                                 #   專案的 owner、admin、有「申請計畫」的成員，個人的本人：照申請規則拒絕（409）、自動核准或等審核；
                                                 #   審核的人：直接生效。回傳 {id, status, start_at, end_at}
POST   /groups/{g}/plans/check                   # 同上的 body，不存：{outcome: in_force|accept|review|reject, items: [{measure, limit, value}]}（v0.34）
PATCH  /plans/{p}                                # {servers?, gpus?, start_at?, end_at?（null：不設結束）, purpose?, tags?}：
                                                 #   回傳 {id, status, change: {id, status} | null}；change 是放大後等審核的變更
POST   /plans/{p}/check                          # 同上的 body，不存：outcome 多了 unchanged（v0.34）
PUT    /groups/{g}/planners                      # {users: [username]}：「申請計畫」給哪些成員（v0.34）；group 的 JSON 有 planners，/me 有 plans_of
POST   /plans/{p}/approve                        # gpus.approve；計畫或變更
POST   /plans/{p}/reject                         # {reason?}
POST   /plans/{p}/withdraw                       # 待審的計畫或變更：申請人、持有者的管理者
POST   /plans/{p}/end                            # 已核准、還沒結束：持有者的管理者或審核的人；還沒開始的等於取消
# team 的 JSON 有 everyone_group（唯讀，§2.4 不變量 10）；v0.31 的 PATCH /teams/{team} {everyone_group} 在 v0.32 拿掉。
# v0.33 拿掉 /groups/{g}/gpu-requests、/gpu-requests/{r}/{extend,take-back,release,…}，改成上面的 plans
GET    /me/todo                                  # kind 多了 identity、gpu
GET    /sync/v1/access                           # 節點的 AccessPlan；ETag、?wait= 長輪詢
GET    /sync/v1/watch?accounts=&nodes=&access=   # 多了 access：plan 的 tag
POST   /sync/v1/node                             # agent 回報：{hostname, gpus: [{uuid, index, model, memory_mb}]}
GET    /install/code-server-hub/conf_gpu.py      # portal 版的 conf_gpu.py

CREATE TABLE nodes (id INTEGER PRIMARY KEY,
                    team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                    token_id INTEGER NOT NULL UNIQUE REFERENCES machine_tokens(id) ON DELETE CASCADE,
                    hostname TEXT NOT NULL, seen_at INTEGER,
                    identity_id INTEGER REFERENCES identities(id) ON DELETE RESTRICT) STRICT;   -- v0.28 拿掉 gpu_mode
CREATE TABLE gpus (id INTEGER PRIMARY KEY, node_id INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                   uuid TEXT NOT NULL UNIQUE, idx INTEGER NOT NULL, model TEXT NOT NULL DEFAULT '',
                   memory_mb INTEGER NOT NULL DEFAULT 0, present INTEGER NOT NULL DEFAULT 1,
                   identity_id INTEGER REFERENCES identities(id) ON DELETE RESTRICT) STRICT;   -- NULL：跟著節點
CREATE TABLE gpu_requests (id INTEGER PRIMARY KEY,     -- 計畫（v0.33；以前叫佔用），與等審核的變更
                           team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                           group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,  -- 未結束的由 service 擋；v0.31 以前 NULL 是 team-everyone
                           nodes TEXT NOT NULL,                -- nodes.id 的 JSON 陣列：伺服器，不會是空的（v0.33 以前是 node_id）
                           gpus TEXT NOT NULL,                 -- gpus.id 的 JSON 陣列，每張的伺服器都在 nodes 裡
                           start_at INTEGER NOT NULL, end_at INTEGER NOT NULL,   -- 253402300799：不設結束
                           purpose TEXT NOT NULL DEFAULT '',
                           status TEXT NOT NULL DEFAULT 'pending'
                                  CHECK (status IN ('pending','approved','rejected','withdrawn','released')),
                           change_of INTEGER REFERENCES gpu_requests(id) ON DELETE CASCADE,  -- 變更：改完的整個計畫（v0.33 以前是延長用的 extends）
                           requested_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                           decided_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                           reason TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL,
                           decided_at INTEGER, released_at INTEGER,
                           told INTEGER NOT NULL DEFAULT 0,    -- 已送的提醒：1 前一天、2 前一小時、3 已結束
                           started_seen INTEGER, ended_seen INTEGER,   -- server 記下已開始／已結束的時間（帶動 serial）
                           CHECK (end_at > start_at)) STRICT;
-- 已核准的計畫新增、改變（伺服器、GPU、時段）、刪除，或記下開始／結束時，team 的 serial 加一（誰能登入在帳號快照裡）
ALTER TABLE teams ADD COLUMN gpu_rules TEXT NOT NULL DEFAULT '{"reject":{"days":14},"accept":{}}';   -- 申請規則（v0.34；取代 gpu_max_days、gpu_auto_*）
ALTER TABLE gpus ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';            -- 標籤（v0.34）
ALTER TABLE gpu_requests ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';
CREATE TABLE group_entitlements (group_id, user_id, entitlement CHECK (entitlement IN ('plans')),   -- v0.34
                                 PRIMARY KEY (group_id, user_id, entitlement),
                                 FOREIGN KEY (group_id, user_id) REFERENCES group_members ON DELETE CASCADE) STRICT;
ALTER TABLE teams ADD COLUMN everyone_group_id INTEGER REFERENCES groups(id) ON DELETE SET NULL;   -- team-everyone（v0.31，不變量 10）
```

### 11.5 分期

1. **身分**（§2.11）：已完成。
2. **節點與 GPU**：已完成，code-server-hub 已接上。
3. **掛載點的身分隔離**（§2.11）：portal 這邊已完成（網頁的可見度、agent 的 `mounts.json`）；NAS 上的權限與 hub 的 `conf_storage.py` 還沒做。
4. **佔用取代節點的模式**（v0.28，§11.1、§11.2）：已完成。
5. **網頁改成 GPU 卡片**（v0.29，§11.4）：已完成。
6. **team-everyone 改成群組**（v0.31，§2.4 不變量 10）：已完成。原本 `group_id` 是 NULL 的佔用，部署時手動改成指向新建的 team-everyone 群組，沒有寫成遷移。 v0.32 改成特殊 group（和 user group 一樣：成員、admin、owner 鎖住，不能刪），建 team 時自動建立；遷移 0029 只加 trigger，既有 team 用 v0.31 手動指定的那個。user group 也不能再加成員：prod 上有一筆（使用者把自己加進自己的 user group），部署時手動刪掉。
7. **計畫取代佔用**（v0.33，§11.2、§11.4）：已完成。一個計畫可以有好幾台伺服器、可以編輯；縮小立即生效、放大要審核；不設結束任何人都能申請、一律審核。遷移 0030 一筆佔用轉成一個計畫。
8. **限制主機上直接用 GPU**（v0.33，§11.3）：已完成，主機上也照計畫給，收回時寬限 5 分鐘後停掉還在用的程序。v0.36 起任何在用自己沒有的 GPU 的程序都一樣處理，包括限制開始前就開著的；看 CUDA context，不看打開的裝置檔。
9. **申請規則、標籤與「申請計畫」**（v0.34，§3、§11.2、§11.4）：已完成。最長天數與自動核准門檻換成勾選式的拒絕／自動核准條件，多了「申請人名下 GPU」；計畫可以標「可共用」、GPU 可以標「需審核」；計畫視窗送出前就顯示結果；owner 與 admin 可以把「申請計畫」給成員。遷移 0032 照原本的設定換成等價的條件。

---

## 12. 後續擴充（記錄，不做）

- 事件推送（long-poll / webhook）取代輪詢；NSS/PAM 即時後端（SSSD 風格）。
- per-host group 過濾、sudoers 匯出、快照簽章（server 私鑰簽、client 驗）。
- libSQL embedded replica 做異地讀取。
- team 級 `posix_hash_scheme` 降級開關（改生成 `$6$`），支援 CentOS 7 / musl 等
  無 yescrypt 的舊機器。
- 同一目錄給多個 group 不同權限：需要 ACL，或在運算節點用 eBPF LSM 判定（NAS 端統一身分）。
- `portal_nfs`（§10.7）改成與檔案系統無關的堆疊式檔案系統，讓同樣的規則也能套用在 NFS 以外的儲存。
