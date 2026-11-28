const primary = document.querySelector("#primary-download");
const mac = document.querySelector("#mac-download");

async function chooseDownload() {
  const { userAgent, userAgentData, platform, maxTouchPoints } = navigator;
  if (userAgentData?.mobile || /Android|iPhone|iPad|iPod|CrOS/i.test(userAgent)) return;

  const os = userAgentData?.platform || platform;
  if (/^Mac/i.test(os) || (!os && /Macintosh/i.test(userAgent))) {
    if (maxTouchPoints > 1) return; // iPadOS can identify as a Mac.
    primary.hidden = true;
    mac.hidden = false;
    document.querySelector("#mac-platform").hidden = true;
    return;
  }

  const windows = /^Win/i.test(os) || (!os && /Windows NT/i.test(userAgent));
  const linux = /^Linux/i.test(os) || (!os && /\bLinux\b/i.test(userAgent));
  const asset = windows ? "windows" : linux ? "linux" : null;
  if (!asset || /\b(?:arm\w*|aarch64|i[3-6]86|WOW64)\b/i.test(userAgent)) return;

  // Chromium can report the CPU even when its user agent is reduced.
  const cpu = await userAgentData?.getHighEntropyValues?.(["architecture", "bitness"])
    .catch(() => null);
  if (cpu?.architecture && cpu.architecture !== "x86") return;
  if (cpu?.bitness && cpu.bitness !== "64") return;

  const link = document.getElementById(`${asset}-download`);
  primary.href = link.href;
  primary.firstChild.textContent = asset === "windows" ? "Windows 版をダウンロード" : "Linux 版をダウンロード";
  link.parentElement.hidden = true;
}

async function showLatestVersion() {
  const response = await fetch("https://api.github.com/repos/coil398/hisyocode/releases/latest", {
    credentials: "omit",
    referrerPolicy: "no-referrer",
  });
  if (!response.ok) return;
  const { tag_name: tag } = await response.json();
  if (typeof tag === "string" && /^v?\d+\.\d+\.\d+$/.test(tag)) {
    document.querySelector("#release-version").textContent = tag;
  }
}

chooseDownload();
showLatestVersion().catch(() => {}); // The static version is visible if the API is unavailable.
