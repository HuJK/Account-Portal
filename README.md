# Account Portal

多機器中心化帳號系統：中央 portal 管理 org / team / group / user，運算節點上的 agent 定期拉取快照、
合併進本機的 `passwd` / `shadow` / `group`，並在 NAS 上建立各專案的存放區目錄。

- 設計：[`DESIGN.md`](DESIGN.md)（中文，為準）、[`DESIGN.en.md`](DESIGN.en.md)
- 工程項目與進度：[`docs/ENGINEERING.md`](docs/ENGINEERING.md)

## 現況

已完成並有測試：管理 API（登入、org、team、帳號、user、group、機器 token、storage、模板、存放區、稽核、批量匯入、自助註冊）、
同步 API、agent（帳號檔合併、ssh key、docker / sudo 群組、存放區目錄、核心模組清單）、核心模組 `portal_nfs`。

網頁介面：開 server 的 `/`。涵蓋上面的管理功能、個人設定（密碼、ssh key、基本資料與聯絡方式、我能用的存放區）、
批量匯入（貼 Google 試算表，或舊機器的 passwd / shadow / group）與自助註冊（`/#/register/{team}`，含審核佇列）。

還沒做：NAS daemon、備份、PAT、一般資源（`/resources`）。
**還沒在實際的節點與 NAS 上跑過**，目前的驗證都在測試與 QEMU 虛擬機裡。

## 試跑

```
cargo test --workspace
sudo test/e2e-local.sh        # server 與 agent 對跑，用暫存目錄，不動這台機器
test/e2e-vm.sh                # 同一條線放進 QEMU：真的 NFS、真的核心模組
```

啟動伺服器並建立第一個管理員：

```
export PORTAL_DB=portal.db
cargo run -p portal-server -- admin root      # 密碼從 stdin 讀
PORTAL_LISTEN=127.0.0.1:8080 cargo run -p portal-server
```

瀏覽器開 http://127.0.0.1:8080/ 登入。在本機用純 HTTP 試時加 `PORTAL_INSECURE_COOKIES=1`，
否則瀏覽器不會送登入 cookie。

伺服器只講 HTTP，正式使用時前面要放一台做 TLS 的反向代理：快照裡有 shadow hash。
`deploy/` 裡有 systemd unit（`portal-server.service`）與 nginx 設定（`nginx-account-portal.conf`）：用名稱連線時是公開 CA 的憑證，用位址連線時是 portal 自己的 CA 簽的憑證（`make-ip-cert.sh`），節點信任後者，不受公開憑證續期影響；其他名稱或位址一律 403。
用 systemd 的 DynamicUser 時，第一個管理員這樣建：
`printf '%s\n' "$PW" | sudo systemd-run --pipe --wait -p DynamicUser=yes -p StateDirectory=account-portal --setenv=PORTAL_DB=/var/lib/account-portal/portal.db /usr/local/bin/portal-server admin root`。
用 API 的方式可以直接看 `test/e2e-local.sh`，它從登入、建 team、建 user 一路做到建存放區。

安裝運算節點（Ubuntu 22.04 / 24.04）：portal 的「機器 token」頁有一行指令，跑的是 [`deploy/install-node.sh`](deploy/install-node.sh)。
它下載的 agent 與核心模組原始碼由 `deploy/build-downloads.sh` 產生，放進 server 的 `PORTAL_DOWNLOADS`
（預設 `/usr/local/share/account-portal`，portal 用自己的 CA 時再放一份 `ca.pem`）。`test/e2e-install.sh <jammy|noble> [ga|hwe]` 在虛擬機裡照這個流程實裝一次。

portal 自己那台（或任何一台掛著 NAS、保留 root 的機器）在同一行指令後面加 `--jobs`：不同步帳號，只負責 NAS 上的工作——自己掛載 portal 列出的掛載點、存放區一建立就建目錄、把舊資料夾搬進存放區、修正權限（`DESIGN.md` §10.8）。這台的 token 可以在本機簽發：`portal-server token <team id> <名稱>`。

手動安裝時，節點上的 agent：設定檔範例在 [`deploy/account-agent.toml`](deploy/account-agent.toml)，
先用 `portal-agent sync --dry-run` 看它打算改什麼，再交給 `deploy/` 裡的 systemd timer。

## 目錄

| 路徑 | 用途 |
|---|---|
| `portal-types` | server、agent、NAS daemon 共用的 JSON 型別 |
| `portal-core` | 領域層：值物件、權限矩陣、service、storage 權限模型。不碰 IO 與 SQL |
| `portal-server` | HTTP 伺服器與 SQLite（migration 在 `portal-server/migrations/`） |
| `portal-agent` | 運算節點客戶端，可編成靜態執行檔（見 `docs/ENGINEERING.md` §1） |
| `portal-nasd` | NAS daemon（Synology / TrueNAS Core），尚未實作 |
| `kmod/portal_nfs` | 運算節點核心模組（C，不在 workspace 內）：NFS 主要 gid 覆寫，以及依節點清單覆寫 group 與權限 |
| `test` | 整條線的端到端測試 |
| `deploy` | systemd unit 與設定檔範例 |

## 授權

Copyright (C) 2026 HuJK

本專案以 [GNU General Public License v3.0 或更新版本](LICENSE)（`GPL-3.0-or-later`）釋出：可以自由使用、修改、散布，
散布修改後的版本時必須以相同授權公開原始碼；不提供任何擔保。

例外：核心模組 [`kmod/portal_nfs`](kmod/portal_nfs) 以 [GPL-2.0](kmod/portal_nfs/LICENSE) 釋出，和 Linux 核心一致。
