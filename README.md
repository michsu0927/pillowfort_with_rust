# 星際牛仔 777 — Rust 後端版

Pillowfort 匯出遊戲的後端權威版：中獎與 RTP 由 Rust server 決定，前端只播動畫。
原始 Pillowfort 匯出包未修改；本專案是複本 + 新後端。

## 用 Docker 跑（建議）

```powershell
docker compose up --build
```

- 遊戲：http://localhost:8080
- 資料：SQLite 存在 named volume `game-data`
- 管理介面只綁 host loopback：`http://127.0.0.1:9093`

換 PostgreSQL：

```powershell
docker compose -f docker-compose.yml -f docker-compose.pg.yml up --build
```

## 本機 cargo 跑

```powershell
cargo run --release -p slot-server
# 公開 http://localhost:8080 ，管理 http://127.0.0.1:9093
cargo run --release -p slot-server -- sim 1000000   # RTP 模擬
cargo test
```

環境變數：`BIND`（預設 `0.0.0.0:8080`）、`ADMIN_BIND`（預設 `127.0.0.1:9093`）、
`DATABASE_URL`（預設 `sqlite://data/game.db?mode=rwc`，換 PG 改成 `postgres://…`）、
`ADMIN_TOKEN`（可選，管理 API 第二道驗證）、`WEB_DIR`、`RUST_LOG`、
`TRUST_PROXY`（只在自己 nginx/Cloudflare 後面才設 `1`，讓 per-IP rate limit 讀 X-Forwarded-For；直接公開時不要設，否則可偽造 IP）、
`REPLAY_CACHE_DIR`（回放 GIF 快取目錄，預設 `data/replays`）。

Rate limit：新建匿名 session 每 IP 每分鐘 10 次、spin 每 IP 每分鐘 120 次（外加每玩家 300ms），超過回 429。

## 管理：curl 加餘額

player_id 在遊戲「說明」賠率表最下方，或 `GET /api/v1/state` 回傳裡（前端用 POST 抓 state 避免快取，GET 仍相容）。

Windows PowerShell 請用 `curl.exe`（`curl` 是 Invoke-WebRequest 的別名，參數不相容），
而且 PowerShell 不支援 `\` 換行，所以下面寫成一行：

```powershell
# 查餘額
curl.exe http://127.0.0.1:9093/internal/admin/players/<player_id>

# 加餘額（request_id 自動產生；amount 可負）
curl.exe -X POST http://127.0.0.1:9093/internal/admin/players/<player_id>/credits -H "Content-Type: application/json" -d '{\"amount\":10000,\"reason\":\"manual top-up\"}'

# 回放驗證：hash chain + 由 event 重建餘額與 projection 核對
curl.exe http://127.0.0.1:9093/internal/admin/players/<player_id>/replay-verify
```

Linux/macOS 把 `curl.exe` 換成 `curl` 即可。

設了 `ADMIN_TOKEN` 時加 header `-H 'X-Admin-Token: <token>'`。

## 回放 GIF：curl 產生

某一局的表演可由 server 依 event log 重演成 GIF（540×960、約 2.4 秒），
產生前會用 RNG seed 重算驗證 outcome。只掛 admin loopback，public port 沒有。

```powershell
# Windows PowerShell：指定 event_id（spin response 裡有），或用 latest 拿最近一局
curl.exe http://127.0.0.1:9093/internal/admin/players/<player_id>/spins/<event_id>/replay.gif -o replay.gif
curl.exe http://127.0.0.1:9093/internal/admin/players/<player_id>/spins/latest/replay.gif -o replay.gif
```

```bash
# Linux/macOS
curl http://127.0.0.1:9093/internal/admin/players/<player_id>/spins/latest/replay.gif -o replay.gif
```

產生的 GIF 會快取在 `REPLAY_CACHE_DIR`（預設 `data/replays/`），同一局第二次直接回快取。

## 玩法

底部三顆按鈕：**說明**（賠率表，含押 10/25/50/100/250 每條線實際派彩）、
**旋轉50次**（自動連轉，再按一次停止）、**旋轉**（單次，或按空白鍵）。
連線顏色：青＝三同、橘＝西部混搭、金＝雙 777、粉紅圈＝飛碟散射。

## 設計要點

- **匿名 session**：HttpOnly cookie，DB 只存 token hash；清 cookie = 新玩家
- **request_id**：每個 request 都有。前端 bet request 用 `crypto.randomUUID()` 產生，
  同時當 idempotency_key，重試同一局重用同一個 id，不重複扣注；curl 省略時 server 自動產生
- **Event log 回放**：append-only `domain_events`，per-player hash chain；
  outcome 可由 grid + config 版本重算，RNG seed 存 server-only 的 `rng_secrets` 可稽核重播
- **DB 可換**：sqlx Any，SQLite 先行、PostgreSQL 換 `DATABASE_URL`；
  遷移時匯出 event、重播重建 projection、核對後切換
- **RTP**：config v1 重新平衡（連線獎金 ÷4、scatter 1×、能量累積放慢），
  模擬 RTP 約 99.11%（bet 25、100 萬局，`sim` 指令驗證）；原版約 401%

## 結構

```
crates/slot-core/    evaluator、RTP config、RNG、模擬（純邏輯）
crates/slot-render/  回放 GIF 渲染（outcome → 動畫 GIF，純函式）
crates/slot-server/  Axum API、匿名 session、event log、admin loopback
web/                 Phaser 前端（素材複製自原始匯出包，AI 生成標註在說明頁）
Dockerfile           multi-stage Rust build
docker-compose.yml   SQLite 預設 + PostgreSQL profile
docker-compose.pg.yml  切換 PG 的 override
docker-compose-gcp.yml GCP 部署（pull Docker Hub image，不 build）
```

## 尚未做（Phase B/C）

- Dioxus 接管 HUD（目前 Phaser + DOM HUD，Dioxus 殼在設計文件 Phase C）
- 帳號綁定（目前匿名）、排行榜
- Phaser 自行託管/SRI、CSP（公開前清理清單）

## License

MIT — see [LICENSE](LICENSE). Third-party notices are in
[LICENSES.txt](LICENSES.txt) (Phaser MIT; fonts under SIL OFL 1.1, see
`web/assets/fonts/OFL.txt`).

