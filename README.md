# local-ai-gateway

一個 API 同時提供 LLM（llama.cpp）和 ComfyUI 工作流。同一時間只有一邊使用 GPU，
換邊時自動卸載另一邊，其他請求依序排隊。AMD 與 NVIDIA 用同一支程式，差別只在 `config.toml`。

## 啟動

先照「安裝到新電腦」準備好 `config.toml`，再於這個資料夾執行：

```powershell
.\local-ai-gateway.exe config.toml
```

- 不需要金鑰：誰能連由 `config.toml` 的 `allow` 決定（見「誰能連進來」）。舊版留下的 `api-key.txt` 已經沒有用，可以刪掉。
- ComfyUI 由閘道負責開和關，**不要自己另外開**：自己開的閘道關不掉，埠不同時還會開出第二個搶 VRAM。
  關掉閘道（Ctrl+C 或強制結束）時，ComfyUI 和 llama-server 也會一起結束。
- 記錄檔在 `logs/`。

### 現況網頁

瀏覽器開 <http://127.0.0.1:9000/>，區網其他裝置則用 `http://這台電腦的IP:9000/`。
會顯示目前在做什麼、排隊數、整張顯卡的 VRAM 用量、已載入的模型和 ComfyUI 狀態，每 2 秒更新。
也可以在這裡換模型、看生圖工作與縮圖；調參數只能在這台電腦上做。
網頁已包在 exe 裡，不用另外複製檔案。

要讓別人用顯卡時，按 VRAM 下面的「讓出顯卡」（有模型或 ComfyUI 開著才會出現）：會等目前的工作做完，
再卸載 LLM 並關掉 ComfyUI。之後有新的請求仍會自動載入。

### 誰能連進來

`config.toml` 的 `[server]` 裡，`allow` 列出可以連的網段或單一 IP。這台電腦自己永遠可以連，其他來源一律回 403，
訊息會寫出對方的 IP，方便你加進清單。改完要重啟閘道。

```toml
allow = ["192.168.0.0/16", "26.1.2.3"]
```

沒寫 `allow` 時，預設允許家用區網（`10.x`、`172.16`～`172.31.x`、`192.168.x`）、Headscale/Tailscale（`100.64.0.0/10`）
和 Radmin VPN（`26.x`）。清單裡的每個人都能用模型、生圖、換模型、看所有生圖工作和讓出顯卡，
不想給整個網段就只列出各自的 IP。

請用 IP 或電腦名稱開啟網頁，不能用含有「.」的網域名稱：這是為了防止其他網站透過你的瀏覽器操作閘道。

### 防火牆

讓區網連進來，要用系統管理員 PowerShell 開防火牆（只開放同一個子網路）：

```powershell
New-NetFirewallRule -DisplayName "local-ai-gateway" -Direction Inbound -Action Allow -Protocol TCP -LocalPort 9000 -RemoteAddress LocalSubnet
```

連線是未加密的 HTTP，只適合信任的區網，不要直接對外網開放。

## 換 LLM、調參數

1. 把 GGUF 下載到 `config.toml` 的 `models_dir` 資料夾，現況網頁幾秒內就會列出來。
   分割檔（`-00001-of-0000N`）要全部下載完才會出現；同一個子資料夾裡的 `mmproj` 檔會自動配對，讓模型能看圖。
2. 按「使用」：載入該模型，成功後設為預設。載入失敗會顯示原因，預設模型不變。
3. 按「參數」：修改該模型的 llama-server 參數。「儲存並載入」立刻試，「只儲存」下次使用時生效。

- 切換模型在區網任何裝置都可以做；**參數只能在這台電腦上改**（遠端桌面進來開 <http://127.0.0.1:9000/>），
  因為 llama-server 的參數可以讀寫這台電腦的檔案。
- 也可以直接改 `config.toml` 的 `[llama]` 部分，存檔就生效。寫錯時會沿用舊設定，並在網頁顯示錯在哪裡。
  `[server]` 和 `[comfy]` 改了才需要重啟閘道。
- 正在回答的請求不會被打斷，切換會排隊等它做完。

常用參數：

| 參數 | 作用 |
|---|---|
| `--ctx-size 32768` | 能記住多長的對話。越大越吃 VRAM |
| `--reasoning off` | 不先思考，回答較快；難題改 `on` |
| `--temp 0.7` | 越低越穩定、越高越有變化。沒寫就用模型檔的建議值 |
| `--fit-target 2000` | 留多少 VRAM（MB）給其他程式。變得很慢時調大 |
| `--cache-ram 16384` | 用多少 RAM（MB）暫存舊對話，接續聊天時不用重讀 |
| `--n-gpu-layers all` | 全部放進顯卡，放不下就會載入失敗。平常不用寫，會自動分配 |

`temperature`、`top_p`、`max_tokens` 也可以在每次 API 請求裡帶，不必改設定。

`config.example.toml` 的值是給 RTX 5090 + 128 GB RAM 的。調整順序：先看 VRAM 有沒有滿，還有空間就優先換
精度較高的量化版，再考慮加大 `--ctx-size`。`--ubatch-size` 請維持預設，加大在 RX 9070 XT 上反而慢很多。

## 安裝生圖模型、LoRA、外掛

1. ComfyUI 沒開的話，在現況網頁按「啟動」。
2. 在**這台電腦**的瀏覽器開 <http://127.0.0.1:8188>，就是完整的 ComfyUI 介面和 Manager。

- `on_demand = true` 時，如果你在 ComfyUI 跑過圖，之後有人呼叫 LLM，ComfyUI 會被關掉。
  正在跑的圖和 Manager 正在安裝的東西不會被打斷，但記得先存好工作流。只裝模型、沒跑圖則不會被關。
- 用 Manager 安裝後按 Restart，閘道會自動把 ComfyUI 帶起來。
- 也可以直接把檔案放進模型資料夾，例如 `loras/`、`checkpoints/`。
- 8188 刻意不對區網開放：ComfyUI 沒有登入機制，而 Manager 可以安裝並執行程式碼。
- 不要同時開 Comfy Desktop 跑同一份 ComfyUI。

## API

| 方法與路徑 | 用途 |
|---|---|
| `GET /` | 現況網頁 |
| `GET /health` | 狀態、排隊數、目前載入的 LLM |
| `GET /v1/models` | LLM 清單 |
| `POST /v1/chat/completions`、`/v1/completions` | 相容 OpenAI，支援串流 |
| `GET /llm` | 模型、各自的參數、設定檔問題 |
| `POST /llm/switch` | 載入並設為預設：`{"model": "名稱"}` |
| `POST /llm/args` | 改參數，限本機：`{"model": "名稱", "args": ["--ctx-size", "32768"]}` |
| `GET /workflows` | 工作流與可用參數 |
| `POST /workflows/{name}/run` | 執行，立即回傳工作 `id` |
| `GET /jobs`、`GET /jobs/{id}` | 工作狀態與結果檔案 |
| `GET /jobs/{id}/files/{n}` | 下載結果 |
| `POST /jobs/{id}/cancel` | 取消（排隊中或執行中都可以） |
| `POST /images` | 上傳輸入圖片（multipart，欄位名 `image`） |
| `GET /comfy/models/loras` | 已安裝的 LoRA；資料夾名可換成 `checkpoints` 等 |
| `POST /comfy/start` | 啟動 ComfyUI，不等它開完 |
| `POST /gpu/release` | 立刻讓出顯卡，例如要玩遊戲時；`on_demand` 模式會連 ComfyUI 一起關掉 |

```powershell
$body = @{ params = @{ prompt = "a red apple" }; loras = @(@{ name = "my.safetensors"; strength = 0.8 }) } | ConvertTo-Json -Depth 5
$job = Invoke-RestMethod http://127.0.0.1:9000/workflows/sdxl-turbo/run -Method Post -Body $body
Invoke-RestMethod "http://127.0.0.1:9000/jobs/$($job.id)"
```

工作的 `status` 是 `queued`、`running`、`succeeded`、`failed` 或 `cancelled`。
工作紀錄和 `.gateway-cache/` 裡供下載的副本，重啟閘道就會清空；原檔仍在 ComfyUI 的輸出資料夾。

## 新增工作流

1. 在 ComfyUI 用 **Export (API)** 匯出，存成 `workflows/名稱.json`。
2. 建立 `workflows/名稱.toml`，寫明呼叫者能改哪些值。`target` 是 `節點編號.輸入名稱`：

```toml
description = "說明"

[params.prompt]
target = "5.text"
required = true

[params.seed]
target = "8.seed"
random = true          # 沒給就隨機

[lora]                 # 選填；LoRA 會插在這個輸出之後
model = ["1", 0]
clip = ["1", 1]        # 選填
```

不用重啟閘道。

## 安裝到新電腦

1. 安裝 ComfyUI 和 llama.cpp。NVIDIA 用 llama.cpp 的 Windows CUDA 版（連同它的 CUDA DLL），AMD 用 ROCm 或 Vulkan 版。
2. 把 ZIP 解壓縮到一個資料夾，不需要裝 Rust。
3. 把 `config.example.toml` 複製成 `config.toml` 並改路徑，`allow` 改成你要開放的網段或 IP。
4. 用 `llama-server --list-devices` 確認顯卡代號，NVIDIA 通常是 `CUDA0`，AMD 是 `ROCm0`。填錯的話，閘道啟動時會提醒。
5. 把 LLM 的 GGUF 放進 `models_dir`，在現況網頁選用。
6. 下載工作流要用的模型，放進 ComfyUI 的 `models/`，檔名要相同（或改 `workflows/` 裡的檔名）：

| 工作流 | 檔案 |
|---|---|
| `sdxl-turbo` | `checkpoints/sd_xl_turbo_1.0_fp16.safetensors` |
| `z-image` | `diffusion_models/z_image_turbo_fp8_e4m3fn.safetensors`、`text_encoders/qwen_3_4b_fp8_mixed.safetensors`、`vae/ae.safetensors` |

想用 ComfyUI Manager（在網頁上安裝外掛和模型），可攜版 ComfyUI 要先在它的資料夾執行一次：

```powershell
.\python_embeded\python.exe -m pip install -r .\ComfyUI\manager_requirements.txt
```

## 已知限制

- **AMD 不要把 `on_demand` 改成 `false`。** 在 RX 9070 XT 上，ComfyUI 生完圖後就算已經釋放模型，Windows 仍會把
  接著載入的 LLM 放進較慢的共用記憶體，速度從約 80 掉到 10 token/s；ROCm 版和 Vulkan 版都一樣。
  把 ComfyUI 整個關掉就會恢復。代價是切回生圖時要重新啟動 ComfyUI，第一張約需 50～60 秒（連續生圖不受影響）。
  要確認是不是這個問題，可在工作管理員「詳細資料」加上「共用 GPU 記憶體」欄位，看 `llama-server.exe` 是否偏高。
- LLM 請求一次處理一個。
- `config.toml` 裡的 `--reasoning off` 讓模型預設不先「思考」。單次請求想開啟，加上
  `"chat_template_kwargs": {"enable_thinking": true}`，並把 `max_tokens` 設大一點。
- 直接在 ComfyUI 網頁按執行時，閒置的 LLM 會自動讓出 GPU；但如果 LLM 正在回答，兩邊會短暫同時使用 GPU。
- 等待排隊或載入模型時不會有任何回應，呼叫端的逾時請設長一點（建議 10 分鐘）。

## 從原始碼編譯

安裝 Rust 後在專案資料夾執行，exe 會在 `target\release\`：

```powershell
cargo build --release
```

這樣編譯的 exe 如果啟動時說缺少 `VCRUNTIME140.dll`，安裝 Microsoft Visual C++ Redistributable (x64)。

## 授權

[MIT](LICENSE)
