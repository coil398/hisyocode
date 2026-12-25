import { $ } from "./dom.js";
import { state } from "./session.js";
import { request } from "./connection.js";
import { promptText } from "./composer.js";

// The PC serves the same app over HTTPS when Tailscale provides a certificate.
// Move there only after this phone has reached it, and carry the pairing over.
export async function moveToHttps() {
  if (location.protocol !== "http:" || /^(localhost|127\.|\[::1\])/.test(location.hostname)) return false;
  const ask = async body => (await request("/phone/secure", {
    headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  }, 4000)).data;
  try {
    const origin = (await ask({}))?.origin;
    if (!origin) return false;
    await fetch(origin + "/webapp/icon-192.png", {
      mode: "no-cors", cache: "no-store", credentials: "omit", signal: AbortSignal.timeout(4000),
    });
    if (promptText($("prompt")).trim() || $("photos").files.length || state.outbox.length || document.querySelector("dialog[open]")) return false;
    const route = new URLSearchParams(location.hash.slice(1));
    if (!route.has("k")) {
      const { code } = await ask({ move: true });
      if (code) route.set("k", code);
    }
    location.replace(origin + (String(route) ? "/#" + route : "/"));
    return true;
  } catch {
    return false;
  }
}
