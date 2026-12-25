import { rpc } from "./connection.js";

const hasWorker = isSecureContext && "serviceWorker" in navigator;
export const canPush = location.protocol === "https:" && hasWorker &&
  "PushManager" in window && "Notification" in window && navigator.standalone !== false;
const worker = hasWorker ? navigator.serviceWorker.register("/webapp/sw.js", { scope: "/" })
  .then(() => navigator.serviceWorker.ready).catch(() => null) : null;
let pushState = null;

if (hasWorker) {
  navigator.serviceWorker.addEventListener("message", event => {
    if (event.data?.route?.startsWith("/#thread=")) location.hash = event.data.route.slice(1);
  });
}

export async function loadPush() {
  const [registration, config] = await Promise.all([worker, rpc("phone.webPushStatus")]);
  if (!registration) throw new Error("通知を準備できません");
  const subscription = await registration.pushManager.getSubscription();
  pushState = { registration, config, subscription };
  return Boolean(subscription && config.registered);
}

export async function togglePush(enabled) {
  const { registration, config } = pushState;
  let { subscription } = pushState;
  if (!enabled) {
    await rpc("phone.webPush", { subscription: null });
    config.registered = false;
    await subscription?.unsubscribe();
    pushState.subscription = null;
    return false;
  } else {
    if (await Notification.requestPermission() !== "granted") throw new Error("通知の許可が必要");
    const publicKey = config.publicKey.replace(/-/g, "+").replace(/_/g, "/");
    const applicationServerKey = Uint8Array.from(atob(publicKey), c => c.charCodeAt(0));
    const oldKey = subscription?.options?.applicationServerKey;
    if (oldKey && new Uint8Array(oldKey).some((byte, index) => byte !== applicationServerKey[index])) {
      await subscription.unsubscribe();
      subscription = null;
    }
    subscription ||= await registration.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey });
    pushState.subscription = subscription;
    await rpc("phone.webPush", { subscription: subscription.toJSON() });
    config.registered = true;
    return true;
  }
}
