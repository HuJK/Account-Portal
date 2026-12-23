# portal_nfs

運算節點上的核心模組。給它一份 NAS 上的目錄清單（每個目錄一個 group、group 權限、other 權限），
它讓 NFS 客戶端做三件事，NAS 端不需要任何配合：

1. **主要 gid 覆寫**：使用者操作某個目錄或檔案時，如果它的 group 是清單裡某個目錄的 group、而且使用者
   確實是成員（用本機完整的群組清單判斷），這次請求就以該 group 當主要 gid 送出。uid 不變，
   所以 NAS 仍然照常檢查權限。這解決 AUTH_SYS 只帶 16 個附加群組的限制。
2. **group 與權限覆寫**：在清單裡的目錄之下，新建的檔案與目錄、`chmod`、`chgrp`、搬進來的東西，
   group 與 group／other 權限位元一律是該目錄在清單裡的設定。清單以外什麼都不改。
3. **清單目錄本身的保護**：清單裡的目錄（portal 的 volume）不能 `rmdir`、不能改名，也不能被別的目錄
   改名蓋掉，root 也一樣，一律回 `EPERM`。這些目錄只由 portal 自己的機器建立、改名、封存、刪除，
   那台機器不載入這個模組。目錄裡面的東西不受影響。

NFSv3 與 NFSv4（4.0／4.1／4.2）共用同一組進入點，都支援。設計說明見 `DESIGN.md` §10.7。

## 狀態

| 環境 | 核心 | 結果 |
|---|---|---|
| Ubuntu 22.04 + HWE（linuxcontainers 映像） | 6.8.0-149 | `test/run-distro.sh jammy`：444 項全過 |
| Ubuntu 24.04 + HWE（同上） | 7.0.0-44 | `test/run-distro.sh noble`：444 項全過 |
| Ubuntu 26.04（同上） | 7.0.0-43 | `test/run-distro.sh resolute`：378 項全過（加入清單目錄保護之前的版本，之後還沒重跑）。26.04 的 HWE 套件目前指向與出廠相同的核心 |
| 最小 initramfs | 6.8.0-155、7.0.0-30 | `test/run-vm.sh`：462 項全過（含子群組的情境）。6.8.0-149、6.8.0-151 只跑過加入清單目錄保護之前的 378 項 |
| 同上，加上 portal 與 agent | 6.8.0-151、7.0.0-30 | 專案根目錄的 `test/e2e-vm.sh`：67 項全過 |
| Ubuntu 22.04 出廠核心 | 5.15.0-208 | 專案根目錄的 `test/e2e-install.sh jammy ga`：以 DKMS 編譯、載入、重開機後自動載入。**只驗證到編譯與載入，`suite.sh` 還沒在 5.15 上跑過** |
| 節點安裝腳本（DKMS） | 5.15.0-208、6.8.0-149（22.04 HWE，gcc-12）、6.8.0-155（24.04） | `test/e2e-install.sh`：三種都通過 |

每一輪都包含 NFSv3、v4.1、v4.2。伺服器是同一台虛擬機裡的 Linux `nfsd`（匯出 tmpfs）。
**Synology 與 TrueNAS 實機都還沒測過。**
只測過 x86_64。

## 建置與載入

```
make                         # 對目前的核心
make KVER=6.8.0-149-generic  # 指定核心，需要該版本的 headers
sudo insmod portal_nfs.ko
```

需要核心有 `CONFIG_KPROBES` 與 `CONFIG_DYNAMIC_FTRACE_WITH_REGS`（或 `_WITH_ARGS`），
一般發行版核心都有。`nfs.ko` 要先載入（用 `modprobe` 會自動處理）。

開了 Secure Boot 的機器不收未簽章的模組，要用 MOK 金鑰簽過；**Secure Boot 的情況還沒測過**。
`dkms.conf` 由節點安裝腳本（`deploy/install-node.sh`）使用，DKMS 會在裝新核心時自動重編。
`make` 會自動改用核心本身的編譯器版本（例如 22.04 HWE 核心的 gcc-12），也可以用 `CC=` 指定。

剛載入時清單是空的，模組什麼都不做，要寫入清單才生效。

## 節點清單

寫進 `/proc/fs/portal_nfs/nodes`（只有 root 能讀寫）。每個目錄一行，最後一行 `commit`：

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

```
sudo sh -c 'cat nodes.txt >/proc/fs/portal_nfs/nodes'    # 整份取代
sudo cat /proc/fs/portal_nfs/nodes                        # 目前生效的清單
sudo sh -c 'echo commit >/proc/fs/portal_nfs/nodes'       # 清空
```

- **欄位**：gid；group 權限 `ro` 或 `rw`；other 權限 `none`、`ro` 或 `rw`（不能高於 group）；
  其餘到行尾是位置，路徑可以含空白。`#` 開頭與空白行會略過。
- **位置是 NAS 上的**，不是節點上的掛載路徑。位址要寫數字（IPv6 用 `[2001:db8::7]:/路徑`），
  路徑是掛載時寫的那個（`/proc/mounts` 的第一欄）加上底下的子路徑。同一個匯出掛在哪裡、
  掛整個 storage 還是只掛某個子目錄、掛載時寫主機名稱還是 IP，結果都一樣。
- **清單是平的**：子目錄另外寫一行完整路徑，順序不拘。
- **誰管一個檔案**：從檔案所在位置往上找，第一個出現在清單裡的目錄。上面的例子裡
  `Dataset/Audio/a/b/x` 歸 `Dataset/Audio`，`Dataset/Text/raw/x` 歸 `Dataset/Text/raw`，
  `Dataset/Text/x` 歸 `Dataset/Text`。`Dataset` 本身不在清單裡，直接放在它底下的東西模組不管。
  清單可以列任何一層的目錄；portal 產生的清單是存放區樹上的每一層，各自寫出完整路徑（`DESIGN.md` §10.3）。
- **整份取代**：到 `commit` 那一行才生效。同一次開檔中任何一行被拒絕（原因寫在 dmesg），
  或沒有 `commit`，舊清單維持不變。每一行都要以換行結尾。
- **查找成本與清單長度無關**：清單是一棵依路徑分段的樹，全部放在一張雜湊表，查找時每段路徑查一次表。
  測試載入 100,010 行的清單，每次查找檢查的表項數與 10 行時相同；載入不到 0.2 秒。上限約一百萬個目錄。
- gid 0 不能列入。

## 參數

在 `/sys/module/portal_nfs/parameters/`，可以隨時改，立即生效。

| 參數 | 說明 |
|---|---|
| `enabled` | 總開關。關掉後所有呼叫原樣通過，清單目錄也不再受保護 |
| `rewrite` | group 與權限覆寫的開關。關掉後只剩主要 gid 覆寫與清單目錄的保護 |
| `stats`（唯讀） | 計數：覆寫次數、建立的身分數、補正次數與失敗數、清單查找次數與檢查的表項數、拒絕刪除或改名清單目錄的次數（`refused`） |
| `hooks`（唯讀） | 每個攔截點是否裝上、被呼叫幾次 |

## 行為細節

在清單裡的目錄之下：

- **新檔案**：group 是該目錄在清單裡的 group；group／other 的讀寫位元依清單；執行位元只有在擁有者有執行權時才給。
- **新目錄**：group 與 group／other 位元依清單（可讀就可進入），一律加 setgid。
- **`chmod`**：擁有者的位元照使用者給的，group／other 位元改回清單的設定。
- **`chgrp`**：一律改回清單的 group。
- **搬移**：跨目錄搬進來的檔案或目錄會補一次修正。只修被搬的那一個，目錄裡面原有的內容不動。
- **只看清單，不看上一層目錄現在的 group 與權限**。上一層的設定不對，新檔案仍然照清單。
- **umask 不影響結果**。建檔時客戶端或伺服器若又套了一次 umask，模組會緊接著補一個 SETATTR。
- **root 不受這些規則限制**，agent 用 root 建立清單裡的目錄並設定權限。（下面清單目錄本身的保護則對 root 也有效。）

清單裡的目錄本身：

- **`rmdir`**：`EPERM`，不會送到 NAS。
- **改名**：被改名的是清單裡的目錄，或改名的目的地正好是清單裡的目錄（會把它蓋掉），都是 `EPERM`；
  `RENAME_EXCHANGE` 兩邊任一是清單裡的目錄也一樣。目的地是清單裡有、但目前不存在的目錄時同樣拒絕。
- **對所有人都一樣**，root 也是。`rewrite=0` 不影響；`enabled=0` 或卸載模組後恢復原本的 NFS 行為。
- **只保護清單裡的目錄本身**：裡面的檔案與子目錄（沒有另外列在清單裡的）照常建立、改名、刪除；
  名字和清單目錄一樣但位置不同的目錄不算。通往清單目錄途中、本身沒列在清單裡的目錄（例如存放區的根目錄、
  樣板目錄）不受保護。`mkdir` 不擋。
- **判斷方式和「誰管一個檔案」相同**：用該目錄在 NAS 上的路徑查清單，必須正好是清單裡的一行。

清單以外：

- 模組不改任何東西：新檔案的 group 與權限、`chmod`、`chgrp` 都是原本的 NFS 行為。家目錄不受影響。
- 主要 gid 覆寫仍然有效：目錄的 group 如果是清單裡某個目錄的 group，成員不受 16 個群組的限制。
- 不在清單裡的 group、非成員的使用者：完全是原本的 NFS 行為。

## 已知限制

- 硬連結進來的檔案不修正（它在原目錄也看得到）。
- 被搬進來的目錄裡既有的檔案、目錄加入清單之前就存在的資料，不會遞迴修正。
- 清單裡的目錄之下無法用 `chmod` 把單一檔案設成私有；要私有就放在清單以外。
- 位址以節點實際連到的 NAS 位址比對。NAS 有多個位址、節點又經由不只一個位址掛載時，每個位址都要列：
  NFSv4.1 以後，同一台伺服器的第二個掛載會沿用第一個掛載的連線。
- NFSv4 伺服器若設了虛擬根目錄（Linux `nfsd` 的 `fsid=0`），掛載路徑和 NAS 上的實際路徑不同，清單要用掛載路徑。
- NAS 如果在伺服器端查群組（Linux `rpc.mountd --manage-gids`，Ubuntu 預設開啟），會丟掉請求帶來的附加群組，
  改用 NAS 自己的帳號資料。NAS 上沒有同一份帳號時要關掉。
- 以 file handle 而不是路徑開啟的物件（例如把 NFS 再匯出），不套用 group 與權限覆寫，清單目錄的保護也不適用。
- 清單目錄的保護只在載入模組的機器上有效：NAS 本身與沒有載入模組的客戶端照樣可以刪除、改名。
- 一次操作牽涉兩個 group 時（跨目錄搬移、目錄的 group 與清單不同），附加群組清單會被裁成 16 個並保證包含需要的那個。
- ACL、xattr 相關的呼叫沒有處理。
- 卸載模組時會等所有進行中的 NFS 呼叫結束。NAS 沒回應時 `rmmod` 會跟著卡住。
- 同一個函式不能同時被 livepatch 或其他會改寫執行位址的工具掛上。
- 模組依賴 `nfs.ko` 的內部函式名稱。名稱對不上時載入會失敗並在 dmesg 說明缺哪一個，不會半套生效。

## 測試

```
test/run-vm.sh                     # 目前的核心，最小 initramfs，約三分鐘
test/run-vm.sh 6.8.0-149-generic   # 指定核心
test/run-distro.sh noble           # 完整的 Ubuntu 映像 + HWE 核心，約十五分鐘；jammy / noble / resolute
```

`run-distro.sh` 從 images.linuxcontainers.org 下載該版本的虛擬機映像（驗證 SHA256，快取在
`~/.cache/portal_nfs`），開機後由 cloud-init 安裝 HWE 核心與標頭檔、重開機、用編譯核心的同一版 gcc
編譯模組，再跑同一份 `suite.sh`。需要 KVM、OVMF、`cloud-localds`，虛擬機要能連外網跑 apt。

`run-vm.sh` 會編譯模組、組一個 initramfs、用 QEMU 開一台虛擬機，在裡面起 NFS 伺服器並以 v3、v4.1、v4.2
各掛一次，跑 `test/suite.sh`。主機上不會載入任何模組，也不會掛載任何東西。

專案根目錄的 `test/e2e-vm.sh` 用同一個虛擬機，把 `portal-server` 與 `portal-agent` 也放進去：
在 portal 建使用者與存放區，agent 建目錄並把清單寫進模組，再以該使用者的身分在掛載點上讀寫。
`run-vm.sh` 為此多認兩個環境變數：`SUITE` 換掉虛擬機裡執行的腳本，`EXTRA_BINS` 列出要一起放進去的程式。

需要 `qemu-system-x86_64`、靜態連結的 `busybox`、`zstd`、`cpio`，以及 NFS 伺服器工具。
主機沒裝 NFS 工具時，把 `nfs-common`、`nfs-kernel-server`、`rpcbind` 三個套件用 `dpkg -x`
解到一個目錄，再用 `NFSUTILS=<目錄>` 指給腳本。

測試用的目錄結構是一個 storage，第一層 `Dataset`、`Models`、`Code`、`Other`，`Dataset` 底下
`Audio`、`Video`、`Text`；一個私密專案 `Proj`，底下是兩個子群組各自的 `data`、`code`；
另有不在清單裡的家目錄。內容：

- 未載入時確實被拒絕（重現問題）；載入後的建立、讀寫、改名、刪除、`chmod`、`chgrp`。
- 往上查找：深三層的檔案、`Dataset` 與 `Dataset/Audio` 同時在清單時各歸各的、
  拿掉 `Audio` 那一行後改歸 `Dataset`、上一層目錄的 group 與權限不對時仍照清單。
- group 唯讀的目錄、所有人可寫的目錄；清單以外不改寫；root 不改寫；非成員仍被伺服器拒絕。
- 子群組（portal 的 `DESIGN.md` §2.12）：同時在專案與子群組裡的人（兩個群組都排在 16 個之外）
  讀寫子群組的目錄、進不了另一個子群組的；只在子群組、不在專案裡的人被專案擋住；
  先 `cd` 進子群組目錄、清掉快取後再讀也照常。
- 清單目錄本身：root 與成員都不能 `rmdir`、改名、把別的目錄改名蓋上去，清單裡有但還不存在的名稱也不能
  當改名的目的地；拒絕都有計數；裡面沒列在清單的子目錄照常改名、刪除。`rewrite=0` 時仍然保護，
  `enabled=0` 與卸載後恢復原本行為（未載入時 root 可以改名、刪除清單目錄）。
- 清單的取代、清空、各種不合法的行、沒有 `commit`。
- 只掛載清單目錄底下的子目錄、用主機名稱掛載、用 IPv6 掛載。
- 100,010 行的清單。
- 各開關；六個行程持續讀寫的同時反覆卸載與載入五次；最後檢查核心訊息沒有錯誤。
