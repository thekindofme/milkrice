// What differs between the Mac and Linux apps on screen: names, shortcuts and how to grant
// access. Loaded before every other script.
// In the browser preview (mock.js, loaded next, stands in for the app) `#linux` shows the Linux wording.
const LINUX = window.__TAURI__ ? /Linux/.test(navigator.userAgent) : location.hash.includes("linux");
const HERE = LINUX ? "this computer" : "this Mac";
const TRAY = LINUX ? "tray" : "menu bar";
// The key that goes with app shortcuts, and how it's written.
const modKey = (e) => (LINUX ? e.ctrlKey && !e.altKey : e.metaKey);
const MOD = LINUX ? "Ctrl+" : "⌘";
const ACCOUNTS = LINUX ? "Settings → Online Accounts" : "System Settings → Internet Accounts";

const PERMS = [
  ["microphone", "Microphone", "Hears your side of the conversation."],
  ["system_audio", "Other participants", LINUX
    ? "Hears everyone else on the call, from what this computer is playing."
    : "Hears everyone else on the call (Screen & System Audio Recording). Milkrice never records your screen."],
  ["calendar", "Calendar", `Knows when meetings start and who's in them. Reads calendars already on ${HERE}.`],
  ["notifications", "Notifications", "Taps you on the shoulder when a meeting starts or notes are ready."],
];
const PERM_PANE = { microphone: "Microphone", system_audio: "Screen & System Audio Recording", calendar: "Calendars", notifications: "Notifications" };

// What to do about a permission that asking for didn't grant.
function permHint(kind, status) {
  if (LINUX) {
    return kind === "calendar"
      ? "This desktop's calendar service didn't answer. Click <b>Allow</b> to try again."
      : "Milkrice can't reach this computer's sound. It records through PipeWire or PulseAudio, so check that one is running and that a device shows up in your sound settings.";
  }
  if (kind === "system_audio") {
    return "System Settings is open at <b>Privacy &amp; Security → Screen &amp; System Audio Recording</b>. Switch <b>Milkrice</b> on — if it isn't listed, click <b>+</b> and pick Milkrice from the Finder window that just opened. macOS only applies this after a restart, so then press <b>Restart Milkrice</b>.";
  }
  return status === "denied"
    ? `macOS remembers an earlier “Don't Allow”. In <b>Privacy &amp; Security → ${PERM_PANE[kind]}</b> (now open), switch <b>Milkrice</b> on.`
    : "macOS didn't show its prompt. Click <b>Allow</b> again; if nothing appears, quit and reopen Milkrice and try once more.";
}

if (LINUX) {
  document.documentElement.classList.add("linux");
  // The page itself is written for the Mac.
  document.querySelectorAll("[title]").forEach((el) => (el.title = el.title.replace("⌘", MOD).replace("this Mac", HERE)));
  document.querySelector(".local-badge").textContent = `● On ${HERE}`;
}
