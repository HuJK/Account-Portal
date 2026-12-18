# Account Portal 工程項目

把 [`DESIGN.md`](../DESIGN.md)（v0.9）拆成可以逐項實作、逐項驗收的工作。
每一項都有編號；程式骨架裡尚未實作的地方用同一個編號標記（`grep -rn "IMP-03" .` 就找得到位置）。

狀態：✅ 已完成並有測試　🟡 部分完成（該列會寫明缺什麼）　⬜ 未開始

---

## 1. 建置與目錄

```
cargo test --workspace                                   # 全部單元與整合測試
cargo clippy --workspace --all-targets -- -D warnings    # lint（CI 會擋）
cargo fmt --all
sudo test/e2e-local.sh                                   # server + agent 對跑，暫存目錄，約 5 秒
test/e2e-vm.sh [核心版本]                                 # 同上，但在 QEMU 裡用真的 NFS 與 portal_nfs，約 2 分鐘

PORTAL_DB=portal.db cargo run -p portal-server -- admin root     # 建立第一個 system admin（密碼從 stdin 讀）
PORTAL_DB=portal.db PORTAL_LISTEN=127.0.0.1:8080 cargo run -p portal-server
```

網頁介面在 `portal-server/web/`（`index.html`、`app.js`、`app.css`），編譯時嵌進 binary，開 `/` 就是。
改網頁時設 `PORTAL_WEB_DIR=portal-server/web`，server 每次請求都從目錄讀，不必重編；只在開發時用。
用純 HTTP 在本機試的時候還要設 `PORTAL_INSECURE_COOKIES=1`，否則瀏覽器不送 `Secure` cookie。

agent 要能在各種發行版的節點上執行，所以編成 musl 靜態執行檔（不依賴節點的 glibc 版本）：

```
rustup target add x86_64-unknown-linux-musl
cargo build -p portal-agent --release --target x86_64-unknown-linux-musl
```

主機有 `musl-tools` 時直接可編。沒有的話，可以借用一般的 gcc 來編 TLS 函式庫裡的 C 程式碼：
在指令前加上 `CC_x86_64_unknown_linux_musl=gcc CFLAGS_x86_64_unknown_linux_musl="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=0 -fno-stack-protector"`。
這個做法編出來的執行檔已用 `AGENT=<路徑> test/e2e-local.sh` 驗過。server 依賴系統的 libxcrypt，不做靜態編譯。

```
portal-types/    wire 型別：snapshot、storage snapshot、匯入 DTO（server / agent / nasd 共用）
portal-core/     領域層：值物件、entity、權限、匯入、storage 權限模型、service、ports。零 IO、零 SQL
portal-server/   axum 路由、SQLite 連線與 migration（migrations/*.sql）
portal-agent/    運算節點上的客戶端
portal-nasd/     NAS 上的 daemon（Linux / FreeBSD）
deploy/          systemd unit
docs/            本文件
```

依賴方向固定為 `server → core → types`、`agent → types`、`nasd → types`。

## 2. 實作約定

1. **service 是唯一寫入路徑**。handler 只做三件事：解析 DTO、組 `Actor`、呼叫 service。
2. **service 的第一行是 `authz::authorize`**。權限矩陣只存在於 `portal-core/src/authz.rs` 的 `match`。
3. **值物件建構即驗證**。字元集、range、hash 格式的規則只寫在 `vo.rs`，其他地方拿到的就是合法值。
4. **匯入與手動建立走同一批 service 方法**，不另開寫入路徑。
5. **trigger 是保底**。規則在 service 與 DB 各寫一次，整合測試對著設計書 §2.4、§10.6 的不變量表逐條打。
6. **hash 與貼上的匯入文字不進 log、不進 audit、不暫存**。`CryptHash` 的 `Debug` 已經不印內容。
7. 未實作的地方回傳 `DomainError::Unimplemented("<編號> …")`（HTTP 501），不要用 `todo!()` 讓行程崩潰。
8. **一個 use case 一個 transaction**。service 是命名空間（`UserService::create(cx, actor, …)`），需要的東西都在 `Cx` 裡；
   server 在 service 回傳 `Ok` 時 commit，否則 rollback，所以 service 互相呼叫仍然是原子的。
9. **agent 以 root 執行，自己再檢查一次**。快照與存放區清單的每個欄位都在 agent 端驗證；
   對使用者寫得到的地方（NAS 上的存放區、家目錄）一律用目錄 fd 操作並拒絕符號連結（`portal-agent/src/fsx.rs`）。

## 3. 里程碑總覽

| 里程碑 | 內容 | 完成後可以做什麼 |
|---|---|---|
| M0 | 骨架 | 編譯、測試、server 啟動、migration 套用（已完成） |
| M1 | 領域核心 | —（已完成） |
| M2 | 資料庫與 repo | —（已完成，備份除外） |
| M3 | 管理 API | 用 API 建 org / team / user / group（已完成，PAT 除外） |
| M4 | 同步與 agent | **A：手動建的帳號同步到運算節點**（已完成，待實機試跑） |
| M5 | 批量匯入 | **B：把現有帳號搬進來（上線門檻）**（已完成） |
| M6 | 自助註冊 | 新成員自己申請（已完成） |
| M7 | 網頁介面 | 不必打 API（已完成） |
| M8 | Storage 與 NAS daemon | **C：專案、存放區、NAS 權限**（portal 端與節點端做法已完成；NAS daemon 未開始） |
| M9 | 上線 | 正式環境 |
| M10 | 運算節點核心模組 | 不靠 NAS 設定就能突破 16 群組上限，存放區底下的 group 與權限依節點清單（模組、agent、API 已串通並在 QEMU 驗過，待實機驗證） |

建議順序是 M1 → M2 → M3 → M4 → M5，之後 M6、M7、M8 可以平行。
M7 的各頁面跟著對應的 API 一起做會比最後一次補齊順。

---

## 4. 工程項目

### M1 領域核心（`portal-core`）

| 編號 | 項目 | 設計書 | 驗收 | 狀態 |
|---|---|---|---|---|
| CORE-01 | 值物件：`Username`、`GroupName`、`Uid`、`Gid`、`IdRange`、`RangeSet`、`CryptHash` | §2.3、§2.6、§2.8 | 非法字元、保留字、range 重疊、含 `:` 或換行的 hash 都建構失敗 | ✅ |
| CORE-02 | Entity 與 sum type（`GroupKind`、`ResourceKind`、`RegistrationStatus`） | §9.2 | 型別齊全 | ✅ |
| CORE-03 | 配號：uid 取 range 內最小可用（已有）；gid 同理 | §4.1 | 跨多段 range、號碼用完回錯誤 | ✅ |
| AUTHZ-01 | 權限矩陣：system / org admin / team admin / 本人 | §3 | 表格驅動測試，一格一列 | ✅ |
| AUTHZ-02 | group owner、group admin 的權限（`Actor` 帶 `owner_of` / `admin_of` / `member_of`），以及建立下層的 `child_policy`；group admin 也能管理 group 的存放區（`ManageVolumes`），轉給別的 group 只限 owner（`TransferVolume`） | §3、§10.6 | owner 能管 admins 與 members，admin 只能管 members | ✅ |
| PWD-01 | 密碼：libxcrypt `crypt_r` FFI，生成 yescrypt，驗證 `$y$` / `$6$` / `$5$`，登入成功後升級 | §8、§9.2 | 與 `openssl passwd`、perl `crypt` 產生的 hash 互相驗證通過；`$1$` 登入拒絕；`$6$` 登入成功後升級為 `$y$` | ✅ |

### M2 資料庫與 repo（`portal-server`）

| 編號 | 項目 | 設計書 | 驗收 | 狀態 |
|---|---|---|---|---|
| DB-01 | Schema 與 trigger（四個 migration 檔；`0004_auth.sql` 是 session 與 audit 的範圍欄位） | §7.2、§7.3、§10.6 | migration 可重複執行 | ✅ |
| DB-02 | 連線管理：單一寫入連線、`BEGIN IMMEDIATE`、讀取連線池，接進 axum state | §7.1 | 24 個併發請求（寫入與讀取混合）全部成功，配號沒有重複；讀取連線寫不進去 | ✅ |
| DB-03 | 不變量測試補齊：§2.4 八條、§2.5 刪除語意、§10.6 六條，每條至少一個測試。目前每條都有測試打到（`db.rs` 與 `tests.rs`），但還沒有照條目編號命名、逐條對照 | §2.4、§2.5、§10.6 | 測試名稱對得上條目編號 | 🟡 |
| REPO-01 | `ports.rs` 的 `Store` trait 與 SQLite 實作（`store.rs`）。記憶體假實作沒有寫，見 §7 | §9.2 | service 測試對著記憶體內的 SQLite 跑，含全部 trigger | ✅ |
| DB-04 | 備份：每日 `VACUUM INTO`，可選 Litestream | §7.1 | 還原演練成功一次 | ⬜ |

### M3 管理 API

| 編號 | 項目 | 設計書 | 驗收 | 狀態 |
|---|---|---|---|---|
| AUTH-01 | 登入、session cookie、登入與改密碼的 rate limit 已完成。**PAT 未做**：腳本目前用登入回傳的 session token 當 Bearer（12 小時到期） | §4.1、§8 | 錯誤密碼連續嘗試被限速；登出後 cookie 失效 | 🟡 |
| SVC-01 | Org / Team CRUD、ranges（縮小 range 時檢查現存 id）、指派 admin | §2.3、§2.5 | 縮 range 留下範圍外的 id 時拒絕 | ✅ |
| SVC-03 | User：建立（可指定 uid 或自動配號）、修改、刪除、重設密碼、綁定 Account | §2.1、§2.6 | 建 user 後 user group 存在；刪 user 後 Account 仍在 | ✅ |
| SVC-04 | docker / sudo 屬性 | §2.8 | 只有 team admin 以上能設；每次變更有 audit；serial 遞增 | ✅ |
| SVC-05 | Group：CRUD、members / admins / owner；刪除時的 `force` 分支；自建專案與 `max_owned_groups`、`max_groups_per_user` | §2.4 第 7 條、§10.1 | 一般 user 建到上限後被拒絕；`force` 刪除後相關 user 的 gid 回到自己的 uid | ✅ |
| SVC-06 | 自助：改密碼（需舊密碼）、ssh key、基本資料白名單 | §4.1 | 改不到 `admin_extra` 與 uid | ✅ |
| SVC-07 | 機器 token：簽發（明文只回一次）、撤銷、驗證、`last_used_at` | §4.2 | DB 只存 SHA-256；撤銷後立即 401 | ✅ |
| SVC-08 | Audit log 寫入與查詢 | §8 | 每個寫入操作都有一筆；內容不含 hash、密碼、token；admin 只讀得到自己範圍的紀錄 | ✅ |
| API-01 | 各路由的 handler。仍回 501 的：自助註冊（M6）、批量匯入（M5）、`/resources`（一般資源，§2.4 第 8 條）、`/sync/v1/storage*`（STO-05） | §4.1 | 路由不再回 501 | 🟡 |

### M4 同步與 agent

| 編號 | 項目 | 設計書 | 驗收 | 狀態 |
|---|---|---|---|---|
| SYNC-01 | `GET /sync/v1/snapshot`：組快照、ETag = serial、304 | §4.2 | serial 沒變時回 304、不查 users 表 | ✅ |
| AGT-01 | 拉快照（Bearer token、`If-None-Match`） | §6.2 第 1 步 | 304 時不碰任何檔案 | ✅ |
| AGT-02 | 管理集合 M，含上次的 ranges | §6.2 第 2 步 | range 縮小後，舊範圍內的殘留帳號被清掉 | ✅ |
| AGT-03 | passwd / shadow / group 合併 | §6.2 第 3 步 | M 以外的行逐位元組不變 | ✅ |
| AGT-04 | 防呆：不動 id < 1000、`min_users_guard`、重複 uid 與非法字元檢查 | §6.2 第 4 步 | 任一檢查失敗就不寫檔；本機有 uid < 1000 的同名帳號時整輪中止 | ✅ |
| AGT-05 | 原子寫入、`/etc/.pwd.lock`（與 `passwd`、`useradd` 同一把鎖）、`.bak`；保留原檔的擁有者與權限 | §6.2 第 5 步 | 寫到一半被 kill，原檔完好（暫存檔 + rename） | ✅ |
| AGT-06 | authorized_keys（central / home） | §6.2 第 6 步 | central 模式下 user 改不到自己的 key 檔；home 模式拒絕符號連結與不屬於該 user 的家目錄；被鎖定的 user 沒有 key | ✅ |
| AGT-07 | docker / sudo 群組成員（合併邏輯已在 `host_groups.rs`），含 `/etc/gshadow` | §6.3 | 群組不存在時略過；手動加入的本機帳號不被移除 | ✅ |
| AGT-08 | state 檔（serial、ranges、agent 加過的成員） | §6.2 第 7 步 | 刪掉 state 後重跑不會誤刪本機帳號 | ✅ |
| AGT-09 | 打包：musl 靜態 binary（編譯方式見 §1，已驗）、systemd unit（`deploy/` 已有）、`--dry-run` 輸出 diff（已完成，不顯示 hash）。**還沒在實際的發行版節點上試跑** | §6.1、§9.4 | Ubuntu 20.04 / 22.04 / 24.04 與 Fedora 各裝一台試跑 | 🟡 |

### M5 批量匯入

| 編號 | 項目 | 設計書 | 驗收 | 狀態 |
|---|---|---|---|---|
| IMP-01 | shadow、group 的逐行解析（passwd 已有） | §5.1 | 壞行只影響該行，回報 textbox 與行號 | ✅ |
| IMP-02 | 試算表解析：TSV 引號規則、CSV 退路、列長度不符（標題對應已有） | §5.4 | 儲存格含換行、Tab 時解析正確 | ✅ |
| IMP-03 | passwd 來源的分類（七條規則） | §5.2 | 每條規則一個測試 | ✅ |
| IMP-04 | 試算表來源的分類：`new` / `conflict` / `invalid` / `duplicate`、電話警告 | §5.4 | 你提供的標題列完整對應（含 Line Display Name、電子郵件地址、時間戳記） | ✅ |
| IMP-05 | preview：diff、`plan_digest`、上限檢查、不回傳 hash | §5.3、§5.5 | 文字或 team serial 一變，digest 就變 | ✅ |
| IMP-06 | commit：重算比對 digest、單一 transaction、uid 變更的順序與互換、匯入目標對覆寫生效、audit | §5.3、§5.5 | 兩人互換 uid 成功；任何一項失敗整批回滾 | ✅ |
| IMP-07 | 兩種順序的端到端測試：試算表→passwd，以及 passwd→試算表 | §5.6 | 兩種順序最後的資料相同（uid 除外，依 §5.6 說明） | ✅ |

### M6 自助註冊

| 編號 | 項目 | 設計書 | 驗收 | 狀態 |
|---|---|---|---|---|
| REG-01 | 申請：未登入者同時建 Account；同 team 只能有一筆 pending | §2.7 | `closed` 的 team 回 404 | ✅ |
| REG-02 | 審核：核准走 `UserService::create`，複製 Account 的 hash；拒絕記理由 | §2.7 | 核准後用申請時的密碼可登入節點 | ✅ |
| REG-03 | 防濫用：rate limit、邀請碼、pending 上限 | §2.7 | — | ✅（pending 上限固定 200，還不能逐 team 設定） |

### M7 網頁介面（原生 JavaScript，見 §7）

| 編號 | 項目 | 設計書 | 狀態 |
|---|---|---|---|
| UI-01 | 版型、登入、依角色顯示選單 | §9.4 | ✅ |
| UI-02 | org / team / user / group 管理頁，含 docker / sudo 勾選 | §3、§2.8 | ✅ |
| UI-03 | 自助頁：密碼、ssh key、基本資料、我的存放區權限 | §4.1、§10.6 | ✅ |
| UI-04 | 匯入頁：兩個分頁、preview 表格、diff、整批設定與確認框；textbox 關閉 spellcheck 與 autocomplete | §5 | ✅ |
| UI-05 | 註冊頁與審核佇列 | §2.7 | ✅ |
| UI-06 | storage、專案、存放區、模板 | §10 | ✅ |

### M8 Storage 與 NAS daemon

| 編號 | 項目 | 設計書 | 驗收 | 狀態 |
|---|---|---|---|---|
| STO-01 | storage 註冊（`resources.kind='storage'`，登記 NAS 位址與路徑）與 storage token 的簽發。storage token 對應的端點是 STO-05 | §10.1、§10.6 | 沒有 team 的 storage 建不出來 | ✅ |
| STO-02 | 模板 CRUD（兩筆預設已在 migration：`dataset`、`models`）。模板只描述連同建立的下層，可巢狀，不決定位置 | §10.3 | 改模板不影響既有存放區；被刪的模板不再是預設 | ✅ |
| STO-03 | `VolumeService`：storage 底下一棵存放區的樹，每一層同一種。`create(Place, NewVolume)` 建在 storage 第一層或另一個存放區底下：位置要允許（`child_policy`），建立者要能代表歸屬的 group（自己、owner / admin 的 group、當場新建）。修改、封存、解除封存、刪除紀錄；上層 `other=none` 時下層須走得到。路徑是上層路徑加名稱（`core::storage::volume_path`），名稱重複回 409 | §10.2、§10.3、§10.6 | 封存後 group 可刪，紀錄失去 group；同一個上層底下另一個 group 用同一個名稱建不出來；權限與路徑函式已有測試 | ✅ |
| STO-04 | 刪 user / group 前檢查名下未封存的存放區 | §10.6 不變量 2 | 回傳要先處理的清單 | ✅ |
| STO-05 | `GET /sync/v1/storage`、`POST /sync/v1/storage/status` | §10.4 | 快照不含 hash 與 ssh key | ⬜ |
| NAS-01 | 輪詢與設定檔 | §10.4 | — | 🟡 |
| NAS-02 | 帳號群組同步流程、撞名撞號回報、清群組快取 | §10.4 | NAS 既有本機帳號不被動到 | ⬜ |
| NAS-03 | 建目錄（上層先於下層）、封存 | §10.4 | 封存後目錄為 `root:root 000`，內容仍在 | ⬜ |
| NAS-04 | 定期修正權限（位元運算已在 `provision.rs`） | §10.4 | `cp -p` 進來的檔案下一輪被修正；不減任何權限 | 🟡 |
| NAS-05 | 回報狀態 | §10.4 | portal 的 storage 頁看得到問題列表 | ⬜ |
| NAS-06 | TrueNAS 後端（`midclt`） | §10.4 | 在 TrueNAS Core 實機建帳號、加群組 | ⬜ |
| NAS-07 | Synology 後端（`synouser` / `synogroup`） | §10.4 | 在 DSM 實機建帳號、加群組 | ⬜ |
| NAS-08 | FreeBSD 與 Synology 的建置方式（交叉編譯或在機器上編） | §10.4 | 兩個平台各有一個可執行檔 | ⬜ |

### M9 上線

| 編號 | 項目 | 設計書 |
|---|---|---|
| OPS-01 | TLS 與反向代理、HSTS；匯入端點的 request body 不進 access log | §8 |
| OPS-02 | 第一個 system admin 的建立方式：`portal-server admin <login>`（已完成） | — |
| OPS-03 | 節點 umask 002（`pam_umask`）、`idmapd.conf` 的 Domain | §10.5 |
| OPS-04 | NAS daemon 開機自動啟動 | §10.5 |
| OPS-05 | 搬遷演練：照 §5.6 匯入一份真實名單，逐台比對節點的 passwd / group | §5.6 |

### M10 運算節點核心模組（`kmod/portal_nfs`）

C 寫的核心模組，不在 Cargo workspace 內。建置與測試方式見 `kmod/portal_nfs/README.md`。

| 編號 | 項目 | 設計書 | 驗收 | 狀態 |
|---|---|---|---|---|
| KMOD-01 | 主要 gid 覆寫：攔截 NFS 客戶端的 VFS 進入點，支援 NFSv3 / v4 | §10.7 | 第 17 個以後的 group 的目錄可讀寫；非成員仍被 NAS 拒絕 | ✅ 6.8、7.0 |
| KMOD-02 | 節點清單（`位址:/NAS 路徑` → gid、group／other 權限）與向上查找：建立、`chmod`、`chgrp`、搬移的結果依所屬節點 | §10.7 | umask 022 / 077 下新檔仍照節點；清單以外不改寫；查找成本與清單長度無關（7 筆與 100,007 筆相同） | ✅ 6.8、7.0 |
| KMOD-03 | 設定介面：`/proc/fs/portal_nfs/nodes`（整份取代，`commit` 才生效）、`enabled`、`rewrite`、`stats`、`hooks` | §10.7 | 可在執行中修改；不合法或不完整的清單不會取代舊的 | ✅ |
| KMOD-04 | QEMU 自動測試：`test/run-vm.sh`（最小環境）、`test/run-distro.sh`（Ubuntu 22.04 / 24.04 / 26.04 映像 + HWE 核心） | — | 378 項全過；讀寫中反覆卸載、載入無核心錯誤 | ✅ |
| KMOD-05 | 6.3 以前核心的相容分支（程式已寫，未編譯；含 22.04 出廠的 5.15） | §10.7 | 在節點實際使用的最舊核心上編譯並跑測試 | ⬜ |
| KMOD-06 | DKMS 套件與 Secure Boot 簽章 | §10.7 | 換核心後自動重編、載入 | 🟡 DKMS 已由 `test/e2e-install.sh` 在 22.04（5.15、HWE 6.8）與 24.04 實跑；Secure Boot 簽章未做 |
| KMOD-07 | 開機自動載入（`modules-load.d`）與載入順序：要早於 NFS 掛載後的第一次存取 | §10.7 | 重開機後不需人工介入 | ⬜ |
| AGT-10 | agent 把存放區清單寫進 `/proc/fs/portal_nfs/nodes`。每一輪都比對，不只在清單有變動時：模組重新載入後清單是空的 | §10.4、§10.7 | 新增或封存存放區後下一輪同步生效；寫入失敗時舊清單仍在；模組重新載入後下一輪補回 | ✅ |
| AGT-11 | agent 以 root 透過 NFS 掛載建立、修正、封存存放區目錄：在掛載表找出 storage 的掛載點；模板目錄不存在時先建（`root:root 0755`）；目錄已存在就檢查擁有者、group、權限並改正 | §10.4 | 多個節點同時執行結果一致；中途失敗後重跑會修好；符號連結一律拒絕；storage 根目錄不存在時不建立任何東西 | ✅ |
| SYNC-02 | `GET /sync/v1/nodes`：存放區清單（NAS 位置、gid、權限、狀態） | §10.6 | 只含該 team 的 storage；ETag = serial | ✅ |
| KMOD-08 | CI：對節點使用的每個核心版本編譯並跑 `run-vm.sh` | — | 核心升級前就知道模組會不會壞 | ⬜ |
| E2E-01 | 整條線的自動測試：`test/e2e-local.sh`（server + agent，暫存目錄，含 TLS 與自簽 CA）、`test/e2e-vm.sh`（QEMU 內真的 NFS、真的模組、真的 `/etc`） | §6、§10.4、§10.7 | 本機 68 項、虛擬機 67 項全過（核心 6.8.0-151、7.0.0-30）；在入口網站建存放區的使用者，其 group 是第 21 個，裝模組前被 NAS 拒絕、裝模組後可寫 | ✅ |

---

## 5. 需要實機驗證的事項

這些不是寫程式能確定的，建議在 M8 之前先驗完，結果會影響實作。

| 編號 | 事項 | 影響 |
|---|---|---|
| VER-01 | Synology DSM 能不能開伺服器端查群組（`--manage-gids`），系統更新後會不會被還原 | 開不了就要啟用 `max_groups_per_user`（SVC-05） |
| VER-02 | TrueNAS 的 `vfs.nfsd.enable_stringtouid` 等 Tunables 是否如預期 | 決定要不要求節點設定 idmapd 網域 |
| VER-03 | 兩台 NAS 既有的本機帳號有沒有落在 team 的 uid / gid range 內 | 有的話要先調整 range |
| VER-04 | 清除 NAS 群組快取的確切指令 | NAS-02 |
| VER-05 | 各節點發行版的 libxcrypt 是否認得 `$y$` | 不認得就需要 §11 的降級開關 |
| VER-06 | Fedora 節點上 `wheel` 群組與預設 sudoers 規則 | AGT-07 |
| VER-07 | `portal_nfs` 對 Synology 實機（NFSv3）：覆寫主要 gid 後第 17 個以後的 group 能否存取；建檔後的 group 與權限；清單裡的路徑與掛載路徑是否一致；`no_root_squash` 下 agent 建目錄 | KMOD-01、KMOD-02、AGT-11 |
| VER-08 | `portal_nfs` 對 TrueNAS Core 實機（NFSv4，FreeBSD 的 nfsd 與 ZFS）：同上，另外確認 `chgrp`、setgid 的行為 | KMOD-01、KMOD-02 |
| VER-09 | 容器內（bind mount 的 NFS 路徑、有 user namespace 時）模組是否如預期 | KMOD-01 |

## 6. 實作時發現並已修正的設計問題

寫 migration 的整合測試時，設計書 §7.3 原本的 trigger 有四處會擋住合法操作。四處都已修正，設計書也同步更新了。

1. **改 uid 會失敗**。`user_group_immutable` 原本禁止 user group 的 gid 有任何變動，連 trigger (c) 的連動也被擋；
   `BEFORE UPDATE` 的 gid 檢查也會先看到「gid 還等於舊 uid」而拒絕。現在放行這兩個過渡狀態。
2. **刪 user 會失敗**。刪除時 user group 的 owner 會先被 `SET NULL`，同一個 trigger 把它當成改 owner 而拒絕。
   現在 user 已不存在時放行。
3. **刪 team 會失敗**。CASCADE 可能先刪到 groups，這時 user 還在，`user_group_no_delete` 就拒絕了。
   現在 team 已不存在時放行。
4. **刪掉有一般資源的 team 會失敗**。`resources.team_id` 先被 `SET NULL`，`group_id` 還沒跟著清掉，範圍鏈 trigger 就拒絕了。
   現在 group 所屬的 team 已不存在時放行；平常單獨把 `team_id` 清掉仍然會被擋。

另外有兩條規則刻意只放在 service 層，沒有 trigger 保底，因為它們會和刪 team 的 CASCADE 衝突：
刪除被當成 primary gid 的 normal group（§2.4 第 7 條），以及縮小仍有現存 id 的 range（§2.3）。

## 7. 實作時做的決定

設計書沒有寫到、或實作後與原本寫法不同的地方。設計書已照這些更新；不同意的話改起來都不大。

| 項目 | 決定 | 原因 |
|---|---|---|
| service 的測試方式 | 沒有寫記憶體假 repo，service 測試直接對記憶體內的 SQLite 跑 | 假 repo 得把 trigger 的行為（自動建 user group、serial、CASCADE）重寫一遍，兩份邏輯遲早不一致。對真的 schema 測，上面第 3、4 個問題就是這樣抓到的 |
| 鎖定的 user | shadow 除了 hash 前加 `!`，到期日也設成 1；agent 不發 ssh key | 只加 `!` 擋不住 ssh key 登入與 cron |
| shadow 的擁有者與權限 | 保留原檔的，不強制改成 `root:root 0600` | Debian / Ubuntu 是 `root:shadow 0640`，改窄會讓靠 shadow 群組讀取的程式失效 |
| 自建專案 | 建立者除了成為 owner，也自動加入成員 | owner 只是 portal 上的角色；不是成員的話，在節點上進不了自己專案的存放區 |
| 自己改密碼 | 同時改 Account 的密碼與該 Account 連結的所有 user 的機器密碼 | 與 §2.7「申請時設的密碼直接可登機器」一致 |
| admin 重設 user 密碼 | 只改機器密碼，不動連結的 Account | 否則 team admin 重設一個 user 就能登入別人的 portal 帳號，包括 org admin 的 |
| 一個 Account 在一個 team | 只能連結一個 user | 自助服務與自建專案都靠「這個 Account 在這個 team 是誰」 |
| agent 發現本機被改過 | 每輪計算自己那幾行的指紋；與上次不同時，即使 portal 沒有新資料也重新套用 | 否則有人改掉一行之後，要等 portal 下次有異動才會修回來 |
| 本機有 uid < 1000 的同名帳號 | 整輪中止，不寫任何檔 | 那一行不歸 agent 管，刪掉或並存都不對，只能請人處理 |
| 封存存放區 | 底下還有未封存的存放區時拒絕 | 上層目錄鎖成 000 之後下層就進不去了 |
| 刪除 storage | 只剩已封存的存放區時允許，連同那些紀錄一起刪；NAS 上的資料不動 | 否則一個 storage 只要封存過東西就永遠刪不掉 |
| agent 的 TLS | rustls 搭配 ring，而不是預設的 aws-lc | ring 用一般的 C 編譯器就能編給 musl，agent 才能是一個到處能跑的靜態執行檔。代價是沒有後量子金鑰交換 |
| 管理 API 的路徑 | `{team}`、`{group}` 等一律是數字 id；集合用 `GET` / `POST`，單一項目另有 `/…/{id}` 的 `GET` / `PATCH` / `DELETE` | 設計書 §4.1 寫的是簡寫 |
| 網頁介面的做法 | 一個網頁加一支原生 JavaScript（`portal-server/web/`），只呼叫 Management API；不用 `askama` + htmx | API 已經完整，網頁當它的客戶端，每個表單就不必再寫一份 server 端處理與權限檢查。沒有建置步驟與外部套件，CSP 只允許同源的 script，文字一律以 `textContent` 放進頁面 |
| 聯絡欄位 | 固定五個 key：`line_id`、`line_display_name`、`facebook_id`、`telegram_id`、`whatsapp_id`（`portal-types::profile::CONTACT_KEYS`），仍存在 `users.extra` | 來自實驗室原本的 Google 表單；固定名稱，網頁、註冊表單、試算表才能對得上，又不必改 schema |
| 匯入時沒有密碼的 user | 不鎖定，只是沒有密碼（hash `!`）；只有舊機器上 `!` 加 hash 的才鎖定 | 設計書原本寫 `locked=true`，但鎖定會連 ssh key 一起停用，與「之後只用 ssh key」矛盾 |
| 匯入時 login 已存在 | 該列只建 User，不綁定 | 名字一樣不代表是同一個人；自動綁定等於把 user 交給那個帳號的主人 |
| 表單上的「無」 | 「無」「沒有」「none」「N/A」「-」當空白 | 舊表單裡大家這樣填「沒有」，存成 ID 沒有意義，還會覆寫現值 |
| 註冊的 login | 未登入者的 login 就是 username，不另外填 | 少一個欄位，也少一種「login 跟 username 不同」的混淆 |
| 註冊必填 | username、密碼、姓名、學號／員工編號（v0.12）、Email | 審核時至少要知道是誰、怎麼聯絡 |
| 註冊 pending 上限 | 固定 200 筆，還不能逐 team 設定 | 設計書寫 team 可設；做成欄位要多一個 migration 與設定項，先用常數 |
| username 有大寫 | 試算表與 passwd / shadow / group 都一樣：只差在大寫的轉成小寫（login、群組名稱與成員也是）。試算表新建時 home 用原本的拼法，例如 `/home/Alyson`；passwd 用它自己寫的 home；已存在的 user 不動 home | 舊名冊有這類名字；Linux 的 username 慣例是小寫，但舊機器上的家目錄是原本的拼法 |
| 用某一欄當 uid | 只收數字，開頭的 0 去掉；空白或不是數字的列不建立；uid 相同的列互斥，預設上面那列 | 舊做法是 `useradd -u <學號>`，它讀數字時也去掉開頭的 0，所以 `0912…` 與 `912…` 會撞號，preview 會把兩列標成互斥 |
| 同名的列 | 不再是「第二筆起不可勾」，改成與同 uid 一樣互斥、可改選 | 舊名冊同一人填了兩次時，後面那筆常是較新的資料 |
| Expire time 欄 | 存在 `admin_extra.expire_at`，不執行 | portal 還沒有 user 到期的功能 |
| 批量停用／啟用／刪除／綁定 | user 清單勾選後一次送出，全在同一個交易：任何一人失敗（例如名下還有存放區）整批不動，錯誤訊息點名是誰 | 部分成功最難收拾：不知道哪些做了、哪些沒做 |
| 批量綁定帳號 | login = username；沒有就建立，已有的只在「沒密碼、沒角色、沒綁任何 user」時接回，並帶入機器密碼 | 刪掉 user 會留下帳號（§2.5），重新匯入後要能接回；有人在用的帳號可能是別人的，仍要手動綁 |
| 專案的名稱與 id | 群組多一個 `display_name`（自由文字，最多 300 bytes，連續空白併成一個）；原本的 `name` 當 id，仍是節點上的群組名稱。網頁上打名稱時自動產生 id（GitHub 式：轉小寫、其他字元變 `-`、數字開頭加 `p-`），沒有英文字母時要自己填 | 名稱要給人看，id 要能寫進 `/etc/group`。owner 能改名稱，id 只有 team admin 能改，因為改 id 會改到節點上的群組名稱 |
| 專案群組可見度 | 公開／公開可讀（預設）／私密，同時是新存放區「其他人」的預設與上限；改嚴格時現有存放區自動降下來 | 使用者要求私密群組的存放區不能被調成別人可讀；「只當預設」擋不住之後被改寬 |
| 存放區是一棵樹（v0.13） | storage 底下每一層都是同一種存放區，層數不限；分區、分類只是管理員建的上層，歸管理用的 group。取代原本「模板目錄 → 存放區 → 子分區」三種東西 | 要能做出 `Dataset/Audio/專案` 這種多一層分類的結構，而 `Code` 又可以少一層；模板目錄是隱含的 `root:root`，不能設定誰能在裡面建 |
| 建立下層是獨立權限 | 每個存放區（與 storage 本身）有 `child_policy`：只有管理者／加上成員／加上 team 內所有人，和讀寫分開。可寫但沒開放只能 mkdir，目錄屬於上層 group。其他人進不去時 `everyone` 自動降成 `members` | 原本和「唯讀」混在一起顯示；`adapters/` 這類要讓所有人各放自己的，原本只能靠模板設定 |
| 誰能替哪個 group 建立 | 位置允許之外，還要能代表歸屬的 group：自己的 user group、自己是 owner 或 admin 的 group、當場新建的 group；team admin 任意。一般成員不能替 group 建 | 每個存放區都以 group 為中心；成員想建就當場開自己的專案，不必先離開去建 group |
| group admin 管存放區 | admin 可以建立、改權限、封存、解除封存；轉給別的 group、改 group 設定、指定 admins 仍是 owner 的 | owner 只有一位，不在時專案就沒人能開存放區；只開「建立」會出現自己建的東西自己不能改 |
| 模板不綁位置 | 模板只描述連同建立的下層（可巢狀）；位置是建立的地方。每個存放區有 `child_template`：有開放建立下層時是預設套用的模板，不套模板建出來的下層沿用它 | 在 `Dataset` 設一次，底下的分類都跟著用；管理員建分類時不會多出 `preprocessed/` |
| 封存保留 group | 封存的紀錄保留原本的 group，owner 與 admins 可以自己解除封存；group 被刪時才清空，之後只有 team admin 能解除並指定新 group。刪除紀錄仍只限 team admin | 原本封存就清掉 group，所以只有 team admin 能解除；釋出名稱的風險（新存放區接手舊目錄）仍寫在畫面上 |
| 上限只看自己的 group | 存放區「其他人」的上限是自己 group 的可見度，不再看上層的 group；「上層其他人進不去時下層要走得到」保留，group 改私密會讓別的 group 的下層走不到時拒絕 | 分區與分類歸管理用的 group，照舊規則它的可見度會蓋過底下所有專案 |
| 不寫舊資料的轉換 | migration 0003 直接改成新結構，0008 併入；正式機手動轉換一次 | 系統還沒上線，NAS 上沒有資料 |
| 匯入舊資料夾與修正權限（v0.14） | portal 只排工作（`volume_jobs`）與顯示進度；一台掛著 NAS 的機器跑 `portal-agent jobs` 領工作、執行、回報。匯入是 NAS 上的 `rename`，不同檔案系統或不同掛載就拒絕，不退回成複製；修正權限套用和核心模組相同的規則，擁有者不動，可重跑 | 舊資料要搬進新系統；同一個 dataset 內改名是瞬間的，複製幾 TB 不是。權限先不管讓資料立刻可用，之後按一次修正 |
| 工作由誰做 | 不指定機器：只有跑 `jobs` 的機器會領。這個模式不同步帳號，順便在清單變動時立刻建目錄 | portal 那台不該多出 121 個可登入的帳號；建目錄不必等運算節點的 2 分鐘 timer |
| 誰能匯入、誰能修正 | 匯入：team admin；有掛載點涵蓋 storage 時，存放區的管理者也可以搬同一個掛載點底下「擁有者是自己」的資料夾（uid 由執行的機器核對）。修正權限：存放區的管理者 | 匯入決定別人的舊資料變成誰的；自己的資料夾本來就能自己清空，搬進自己管的存放區不多給任何權力。修正只是把目錄變成存放區已經設定的樣子 |
| 掛載點是獨立的清單 | team 的 `mount_points`（NAS 位址 + 路徑），只有 system admin 能改（它決定 portal 這一側的機器掛載什麼），和 storage 沒有外鍵；storage 落在哪個掛載點底下是每次算出來的。不檢查有沒有涵蓋：沒涵蓋就沒作用，之後登記的 storage 自動套用 | 一個分享底下可能不只一個 storage，之後還會加別的 pool；先設好掛載點、後登記 storage 是正常順序，不該被擋 |
| 自動掛載 | `portal-agent jobs` 把 portal 列出的掛載點掛到 `/mnt/account-portal/{位址}/{路徑}`；只在行程有權限（root 加 `CAP_SYS_ADMIN`、有 `mount.nfs`）時做，否則略過並說明；不自動卸載 | portal 那台不必手寫 fstab，新增掛載點後幾秒內就掛上；卸載可能拔掉正在跑的工作，留給人決定 |
| 瀏覽一次一層（v0.15） | 存放區清單分頁、可搜尋、可只看自己的；存放區頁用路徑列與分頁取代整棵樹；總覽只列自己群組的與釘選的；建立改成走到那一層再按 | 一般使用者的功能原本埋在 team → Storage；專案上千時整棵樹與「所有位置」下拉都無法閱讀，1 萬專案時每頁下載 8–14 MB |
| 規模（v0.15） | `volumes(parent_id)`、`volumes(group_id)` 加索引；節點清單的「底下有沒有存放區」改成查集合 | 實測節點清單從 3 千到 1 萬專案時間變 10 倍（平方）；一層一層查會一直用到這兩個欄位 |
| 檔案瀏覽器（v0.16） | 從掛載點看 NAS 上實際的資料夾與檔案，由 `portal-agent jobs` 的另一條執行緒即時回答（保持開啟的請求）；只列出、不讀內容。看得到的範圍用提問者的 uid / gid 對權限位元判斷，和節點上一致。納管區標出存放區，未納管區可把自己的資料夾匯入既有或新建的存放區，可接著修正權限 | 使用者不知道舊資料在 NAS 上的路徑，原本只能打字；portal 自己沒有掛載也不該有 root，所以交給已經有的那台機器。工作迴圈會被長時間的修正權限佔住，所以列目錄要另一條執行緒 |
| Quota（v0.17） | 每人 `userquota@uid`、每個專案 `groupquota@gid`，設在掛載點背後的 ZFS dataset 上；預設值每個掛載點各一份，可個別調整。`portal-agent jobs` 用 ssh 加 `zfs allow` 委派的帳號設定並讀回用量，NAS 上不裝東西。預設只讀用量（observe），確認後才套用 | quota 無法透過 NFS 設；TrueNAS Core 的 API key 等同 root，委派帳號只能動 quota；已經超過的人一套用就不能寫，所以先看再套 |
| 角色（v0.18） | 權限 → 角色 → 綁定（帳號、角色、team）三段式；權限寫死在程式、角色是資料列、原有的 system / org / team admin 不變並視為擁有範圍內全部權限。內建審核員與稽核員 | 之後會有專門的審核員，不該為了審核就給整個 team admin；照主流的 RBAC 形狀做，之後加角色是加資料不是改程式 |
| 專案群組審核（v0.18） | team 可開啟；開啟後使用者自建的群組是 `pending`，不同步到節點、不能有存放區，要有 `groups.approve` 的人同意。退回附原因，申請人可撤回。管理員建立的不用審核 | 群組會佔 gid 與 NAS 上的目錄，實驗室想先看過再放行 |
| ModelWeight 改名 Models（v0.18） | 模板 key `models`、名稱 `Models`；正式機的分區與目錄一次性手動改名，程式不留相容碼 | 系統還沒正式上線 |
| 專案群組的用途說明與 quota（v0.19） | `groups.description`、`groups.quota_bytes`（API 上 0 = 不限，預設 1 TiB）；超過預設要管理員或審核的人同意；專案的上限依序取掛載點上的個別設定、群組自己的 quota、掛載點的專案預設 | 審核的人要知道這個專案做什麼、要多少空間才能決定 |
| 工作平行化（v0.19） | 一台機器同時做多個工作（修正權限最多 4 個，匯入不佔名額且優先），一個修正權限用 8 條執行緒掃；領工作時帶手上的清單 | 正式機上一個 200 萬項的修正跑了四十多分鐘，後面瞬間就能完成的匯入一直排隊 |
| 運算節點不建立目錄（v0.20） | `storage.provision` 預設改成 false；只有 `--jobs` 安裝的那台（或明確加 `--provision` 的節點）建立、修正、封存存放區目錄。運算節點只同步帳號、ssh 公鑰、交清單給核心模組 | jobs 那台已經在清單一變就建目錄；每台節點再做一次就得讓 NAS 對所有節點保留 root，也讓多台機器同時改同一批目錄 |
| 長輪詢與內容雜湊（v0.21） | ETag 改成內容雜湊；`?wait=` 長輪詢、`/sync/v1/watch` 一條連線等兩份；`portal-agent follow` 常駐，timer 改 15 分鐘當保險；兩者用檔案鎖排隊（後到的等） | 變動要一秒內到節點；serial 任何異動都會變，用它當 ETag 會讓無關的變動也叫醒所有節點 |
| 只處理有變動的目錄（v0.21） | 工作程式比對上一份清單，只碰條目有變的存放區；全部檢查只在啟動與每天一次 | 變動只從網頁來，不需要每次都透過 NFS 全部看一遍；上萬個存放區時全部看一遍要半分鐘 |
| 改名、刪除、垃圾桶（v0.21） | 都是工作；封存搬進 `<storage>/.trash/<id>-<名稱>`，紀錄路徑跟著改（不必重建 UNIQUE 限制），名稱立刻可用；永久刪除只有 team admin；佈局鎖避免工作程式把剛搬走的目錄建回來 | 只有一台機器動目錄之後，改名與搬移才有唯一的執行者 |
| 核心模組擋住清單目錄的 rmdir 與改名（v0.21） | 對所有人包括 root 回 EPERM，只看目錄本身；`enabled=0` 或卸載才解除 | 第二層保險：NAS 端已靠 root 擁有與 sticky bit 擋住一般使用者 |
| user group 100 GiB、掛載點各自決定算什麼（v0.21） | 專案群組預設維持 1 TiB；user group 預設 100 GiB（資料庫 trigger，任何方式建立的使用者都有），只有 team admin 能改；掛載點三個開關：計入每個人、專案群組、user group | group quota 算整個 dataset 裡帶那個 gid 的檔案，user group 又是使用者的主要群組，所以放 home 的 dataset 不能算 user group；哪個 dataset 放什麼是設定，不寫在程式裡 |
| 待辦與通知（v0.22） | 待辦不存、每次從申請算出（任一審核者決定後大家的都消失）；通知每帳號一份存表，保留 200 則，不通知自己做的事；側邊欄數字換頁與每分鐘更新 | 審核的人要知道有東西在等；申請的人要知道結果，不必自己回來看 |
| 新使用者的 home（v0.23） | team 設定 home 在 NAS 的位置、模板、權限；資料庫 trigger 在建立 user 時標記，jobs 那台建立；已存在就不動；既有 user 不自動補建 | 位置屬於設定、程式不寫死 dataset；不碰既有 home 才不會和搬家衝突 |
| 用語 | 網頁上「群組」改稱「專案群組」；user group、主機群組、匯入時的 posix 群組不改 | 與 user group 區分 |
| 節點安裝 | portal 提供 `/install/node.sh` 與下載檔（agent、模組原始碼、CA），「機器 token」頁給一行指令；token 在節點終端機輸入，不放進指令；模組走 DKMS、用核心自己的編譯器版本 | 一台一台手動照文件做容易漏；token 放進指令會留在 shell 歷史 |
| 學號／員工編號 | 必填、數字、在 uid 範圍內、不和別人的學號或 uid／gid 重複；核准與手動新增時 uid 預設等於它；自動配 uid 跳過別人的學號；匯入不檢查 | 實驗室一直拿學號當 uid；匯入的是舊資料，擋下來就搬不過來 |
| 網頁語言 | 中英文對照寫在同一處（`tr('中文', 'English')`），依瀏覽器語言預設，可切換並記在瀏覽器 | 不另外維護字典檔，改字時兩種語言一起改 |
| 站台憑證（v0.30 改用 nginx） | 用名稱連線：公開 CA 的憑證，由外部的腳本續期後 `nginx -s reload`；用位址連線：portal 自己的 CA 簽的憑證（`deploy/make-ip-cert.sh`，825 天，到期前重簽），節點只信任這個 CA | 節點不該因為公開憑證晚了續期就停止同步；825 天是 macOS 對匯入的 CA 接受的上限 |
| `open` 模式自動核准 | 以「系統」身分走 `UserService::create`，稽核沒有 account | 申請人自己沒有建 user 的權限，又不想為它開第二條建立路徑 |
| CSRF | 不另發 token | session cookie 是 `SameSite=Strict`，而且每個寫入都要 JSON body，別的網站的表單送不出來 |
| 為網頁補的 API 欄位 | `GET /me` 多了 `owner_of` / `admin_of` / `member_of`；`GET /volumes/{v}` 多了 `children`；`GET /storages/{s}` 多了 `volumes`；`GET /orgs/{org}/teams` 帶範圍 | 網頁要知道該顯示哪些按鈕、要畫存放區樹；權限仍由 server 判斷 |

