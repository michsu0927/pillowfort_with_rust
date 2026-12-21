# 回放 GIF 規劃（curl → Rust → .gif）

前端不再有回放按鈕。回放改成 server 端產生 GIF：用 curl 打 admin
loopback API，Rust 依 domain event 記錄的 outcome 重演前端表演，輸出
`.gif` 檔。好處：結果可分享、可存證，且渲染的是 server 結算的真相，
不是 client 自行宣稱的畫面。

## 介面（規劃）

```bash
# 指定某一局（event_id 從 spin response 或歷史 API 取得）
curl http://127.0.0.1:9093/internal/admin/players/<player_id>/spins/<event_id>/replay.gif \
  -o replay.gif

# 最近一局（方便測試）
curl http://127.0.0.1:9093/internal/admin/players/<player_id>/spins/latest/replay.gif \
  -o replay.gif
```

- 只掛在 admin listener（loopback，compose 只 publish 127.0.0.1:9093），
  沿用 `ADMIN_TOKEN` 驗證；public listener 不註冊此路由。
- 回應 `Content-Type: image/gif`，`Content-Disposition: attachment`。
- 未來若要公開分享，再加 signed token 連結，不直接開放此 endpoint。

## 資料來源

- `domain_events` 中該 `SpinSettled` event 的 payload：`outcome.grid`、
  `line_wins`（含 `line_index`）、`scatter_win`、`surge_triggered`、
  `surge_multiplier`、`final_total_win`、`bet`、`balance_before/after`。
- 產生前先跑既有 replay-verify 邏輯（hash chain + 由 seed 重算
  outcome）；不一致直接回 409，不產生 GIF，避免做出與帳本不符的圖。
- 洗牌動畫的隨機圖示前端沒有記錄，GIF 用 event_id hash 當種子做
  deterministic shuffle，同一局每次產生畫面一致。

## 渲染（新 crate `slot-render`，純函式、無 IO 依賴 DB）

- 輸入：outcome + bet + balance + assets 路徑；輸出：GIF bytes。
- 尺寸 540×960（直式，跟手機版面一致），12 fps，約 2.4 秒、29 frames，
  loop 播放。預估檔案 1–3 MB。
- 時間軸：
  1. 0.0–0.8s：三軸洗牌（deterministic 圖示輪替）
  2. 0.8 / 1.1 / 1.4s：左到右依序停軸，落在 outcome.grid
  3. 1.4–1.8s：payline 連線高亮（依 line_wins.line_index 畫線＋圈選）、
     散射飛碟標記
  4. 1.8–2.4s：贏分 banner（暴衝時顯示 ×2/×3/×5 與最終獎金），
     HUD 餘額跳到 balance_after，停格
- 技術：`image` + `imageproc` 做合成/畫線，`gif` crate 編碼，
  `ab_glyph` 用既有 ChakraPetch/SpaceMono 字型畫 HUD 與 banner 文字。
  背景圖 cover 裁切、sprite alpha 合成，素材直接讀 `web/assets/`，
  不新增美術資源。
- 效能：渲染走 `spawn_blocking`；結果快取到 `/data/replays/<event_id>.gif`
  （event 不可變，快取永遠有效），第二次 curl 直接回檔案。

## 驗證

- 單元測試：固定 outcome 產生 GIF，解碼檢查 frame 數、尺寸、
  最後一 frame 的格子圖示與 outcome.grid 一致（取樣像素或比對
  渲染中間狀態）。
- 整合測試：本地起 server，spin 一局後 curl replay.gif，
  確認 200、image/gif、檔案可解碼；錯誤 player/event 回 404；
  public port 打同一路徑回 404。

## 分期

1. MVP：admin endpoint + slot-render（洗牌、停軸、payline、banner、
   HUD）+ 快取 + 測試。
2. 潤飾：粒子/光束暴衝演出、餘額數字滾動、frame 差分壓縮檔案大小。
3. 可選：signed share link、前端「分享這一局」按鈕（產生連結而非
   前端回放）。
