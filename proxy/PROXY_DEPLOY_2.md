# Deploying the flyLauncher AI Proxy (Cloudflare Worker)

The launcher binary never contains an upstream provider API key. Instead, it sends requests to `AI_PROXY_URL` (`src-tauri/src/core/ai_config.rs`) with a random per-install `X-FlyLauncher-Token` header.

## 1. Prerequisites
```bash
npm install -g wrangler
wrangler login
```

## 2. Configure the Secret Key
From the `proxy/` folder containing `cloudflare-worker.js` and `wrangler.toml`:
```bash
wrangler secret put GEMINI_API_KEY
```
Paste your Gemini API key when prompted. The secret is encrypted at rest in Cloudflare and never committed to git or bundled into flyLauncher.

## 3. Deploy
```bash
wrangler deploy
```
Wrangler outputs your live Worker URL, e.g.:
```
https://flylauncher-ai-proxy.<your-subdomain>.workers.dev
```

## 4. Point the Launcher to Your Proxy
Update `AI_PROXY_URL` in `src-tauri/src/core/ai_config.rs`:
```rust
pub const AI_PROXY_URL: &str = "https://flylauncher-ai-proxy.<your-subdomain>.workers.dev/v1/chat";
```
To change models for any agent, edit `MODEL_AGENT1_ENHANCER`, `MODEL_AGENT2_ARCHITECT`, `MODEL_AGENT3_AUDITOR`, or `MODEL_QUESTS` in the same file and rebuild.
