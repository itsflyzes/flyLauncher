/**
 * flyLauncher AI Proxy — Cloudflare Worker
 *
 * Holds the upstream provider API key in a Cloudflare Worker secret (never in the launcher).
 * Validates the launcher's per-install random token, rate-limits per token, and caps output tokens.
 */

const ALLOWED_ROLES = new Set(["enhancer", "architect", "auditor", "quests"]);
const MAX_OUTPUT_TOKENS_CAP = 4096;
const RATE_LIMIT_WINDOW_MS = 60_000;
const RATE_LIMIT_MAX_REQ = 24;

// In-memory sliding window per isolate (for global enforcement attach a Cloudflare KV or Durable Object)
const tokenHits = new Map();

function checkRateLimit(token) {
  const now = Date.now();
  const prev = (tokenHits.get(token) || []).filter((ts) => now - ts < RATE_LIMIT_WINDOW_MS);
  if (prev.length >= RATE_LIMIT_MAX_REQ) {
    tokenHits.set(token, prev);
    return false;
  }
  prev.push(now);
  tokenHits.set(token, prev);
  if (tokenHits.size > 5000) {
    for (const [k, v] of tokenHits.entries()) {
      if (!v.length || now - v[v.length - 1] >= RATE_LIMIT_WINDOW_MS) {
        tokenHits.delete(k);
      }
    }
  }
  return true;
}

function jsonResp(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json",
      "Cache-Control": "no-store",
    },
  });
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (request.method !== "POST" || url.pathname !== "/v1/chat") {
      return jsonResp({ error: "Not found" }, 404);
    }

    // 1. Validate per-install random token (32-128 hex/uuid chars)
    const token = (request.headers.get("X-FlyLauncher-Token") || "").trim();
    if (token.length < 32 || token.length > 128 || !/^[a-fA-F0-9-]+$/.test(token)) {
      return jsonResp({ error: "Invalid client token" }, 401);
    }

    // 2. Per-token rate limit
    if (!checkRateLimit(token)) {
      return jsonResp({ error: "Rate limit exceeded" }, 429);
    }

    let body;
    try {
      body = await request.json();
    } catch {
      return jsonResp({ error: "Malformed JSON" }, 400);
    }

    const role = String(body.role || "enhancer").toLowerCase();
    if (!ALLOWED_ROLES.has(role)) {
      return jsonResp({ error: "Unsupported role" }, 400);
    }

    const messages = Array.isArray(body.messages) ? body.messages : [];
    const sysMsg = messages.find((m) => m && m.role === "system")?.content || "";
    const userMsg = messages.find((m) => m && m.role === "user")?.content || "";
    if (!userMsg.trim()) {
      return jsonResp({ error: "Empty prompt" }, 400);
    }

    const temperature = Math.max(0, Math.min(1, Number(body.temperature ?? 0.25)));
    const maxOutputTokens = Math.max(
      128,
      Math.min(MAX_OUTPUT_TOKENS_CAP, Number(body.max_output_tokens || 2048))
    );
    const model = String(body.model || env.DEFAULT_MODEL || "gemini-2.5-flash").replace(/[^a-zA-Z0-9._-]/g, "");

    // 3. Forward to upstream provider using server-side secret (`GEMINI_API_KEY`)
    if (!env.GEMINI_API_KEY) {
      return jsonResp({ error: "Proxy upstream key not configured" }, 503);
    }

    const upstreamUrl = `https://generativelanguage.googleapis.com/v1beta/models/${encodeURIComponent(model)}:generateContent?key=${encodeURIComponent(env.GEMINI_API_KEY)}`;
    const upstreamPayload = {
      systemInstruction: { parts: [{ text: String(sysMsg).slice(0, 12000) }] },
      contents: [{ role: "user", parts: [{ text: String(userMsg).slice(0, 48000) }] }],
      generationConfig: {
        temperature,
        maxOutputTokens,
        responseMimeType: "application/json",
      },
    };

    try {
      const up = await fetch(upstreamUrl, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(upstreamPayload),
      });
      if (!up.ok) {
        return jsonResp({ error: "Upstream provider error" }, up.status === 429 ? 429 : 502);
      }
      const data = await up.json();
      const text = data?.candidates?.[0]?.content?.parts?.[0]?.text || "";
      if (!text.trim()) {
        return jsonResp({ error: "Empty upstream response" }, 502);
      }
      return jsonResp({ text, model });
    } catch {
      return jsonResp({ error: "Upstream request failed" }, 502);
    }
  },
};
