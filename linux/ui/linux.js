
/* ---- Linux additions. Joined to Nearo/Web/NearoWeb.js by linux/build.rs. ---- */

const isDesktop = token === "desktop";

function localClock() {
  return new Date().toLocaleTimeString([], { hour: "numeric", minute: "2-digit" }).replace(/\s*[AP]M/i, "");
}

/* Settings that differ on Linux. */
function webAccessGroup(s) {
  if (!isDesktop)
    return group(
      "Web access",
      pref("Address", esc(s.webDomain)) + pref("Available on this computer", button("Turn off web access", null, "stopWeb"))
    );
  return (
    group(
      "Web access",
      toggle("Serve Nearo in a browser", "webAccess", s.web) +
        (s.web
          ? pref("Private link", `<span class="actionrow">${button("Open", null, "openWeb")}${button("Copy link", "clipboard", "copyWeb")}</span>`)
          : "") +
        (s.webProblem ? empty(s.webProblem) : "")
    ) + '<p class="help-text">Only works on this computer, while Nearo is running.</p>'
  );
}
function folderPref(p) {
  if (!isDesktop) return pref("Save received files in", esc(p.folder));
  return pref(
    "Save received files in",
    `<span class="actionrow">${button(p.folder, "folder", "chooseFolder", p.id)}${
      p.customFolder ? button("Reset", null, "resetFolder", p.id) : ""
    }</span>`
  );
}
function inputPref(s) {
  const states = {
    Allowed: "Allowed",
    Asking: "Waiting for your answer…",
    Unavailable: "Not available on this desktop",
  };
  return pref("Phone as trackpad and keyboard", states[s.input] || button("Allow…", "settings", "permission", "accessibilityPermission"));
}

/* Remote Input: this computer's pointer and keyboard on the phone. */
const specialKeys = {
  Backspace: 1, Tab: 2, ArrowLeft: 4, ArrowUp: 5, ArrowRight: 6, ArrowDown: 7, PageUp: 8, PageDown: 9,
  Home: 10, End: 11, Enter: 12, Delete: 13, Escape: 14, Control: 17, Alt: 18, Shift: 19, Meta: 20,
  ...Object.fromEntries(Array.from({ length: 12 }, (_, i) => ["F" + (i + 1), 21 + i])),
};
const isModifier = (key) => ["Control", "Alt", "Shift", "Meta"].includes(key);
const remote = { device: "", phone: true, dx: 0, dy: 0, frame: 0, scroll: 0, dragging: false, down: 0, solo: "" };

function sendInput(input) {
  act("remoteInput", { device: remote.device, input }).catch((error) => {
    document.exitPointerLock?.();
    toast(error.message);
  });
}
function openRemoteInput() {
  if (!d.remoteInput) {
    toast("Turn on Remote input for this computer in KDE Connect on " + d.name + ".");
    return;
  }
  remote.device = d.id;
  remote.phone = ["phone", "tablet"].includes(d.type);
  dialog(
    "Remote Input",
    `<div class="remote-pad" id="remote-pad" tabindex="0"><span class="remote-icon">${icon("monitor")}</span><b id="remote-title"></b><p id="remote-help"></p></div>
     <div class="remote-row">${button("Left click", null, "remoteKey", "singleclick")}${button("Middle click", null, "remoteKey", "middleclick")}${button("Right click", null, "remoteKey", "rightclick")}${button("Back", null, "remoteKey", "back")}</div>
     <div class="remote-row"><input id="remote-text" aria-label="Text to send" placeholder="Text to send" autocomplete="off">${button("Send", "send", "remoteText")}</div>`
  );
  $("modal").classList.add("remote");
  $("remote-pad").addEventListener("click", () => {
    if (!document.pointerLockElement) $("remote-pad").requestPointerLock();
  });
  $("remote-text").addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      sendRemoteText();
    }
  });
  remoteState();
}
function sendRemoteText() {
  const field = $("remote-text");
  if (field?.value) sendInput({ key: field.value });
  if (field) field.value = "";
}
function remoteState() {
  const locked = Boolean(document.pointerLockElement);
  if (!$("remote-pad")) return;
  $("remote-pad").classList.toggle("locked", locked);
  $("remote-title").textContent = locked ? "Controlling " + d.name : "Click here to control " + d.name;
  $("remote-help").innerHTML = locked
    ? "Press <kbd>Alt</kbd> <kbd>X</kbd> or <kbd>Esc</kbd> to unlock, or click both mouse buttons together."
    : "Your pointer and keyboard go to the phone until you unlock them.";
}
document.addEventListener("pointerlockchange", () => {
  if (!document.pointerLockElement && remote.device) {
    if (remote.dragging) sendInput({ singlerelease: true });
    sendInput({}); // An empty request hides the pointer on the phone.
    remote.dragging = false;
    remote.down = 0;
  }
  remoteState();
});
document.addEventListener("pointerlockerror", () => toast("This desktop didn’t let Nearo hold the pointer. The buttons and text field still work."));
const whileLocked = (type, handler) =>
  document.addEventListener(
    type,
    (event) => {
      if (!document.pointerLockElement) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      handler(event);
    },
    { capture: true, passive: false }
  );
whileLocked("mousemove", (event) => {
  if (remote.down & 1 && !remote.dragging) {
    remote.dragging = true;
    sendInput({ singlehold: true });
  }
  remote.dx += event.movementX;
  remote.dy += event.movementY;
  // One request per frame, however fast the mouse reports.
  remote.frame ||= requestAnimationFrame(() => {
    remote.frame = 0;
    if (remote.dx || remote.dy) sendInput({ dx: remote.dx, dy: remote.dy });
    remote.dx = remote.dy = 0;
  });
});
whileLocked("mousedown", (event) => {
  remote.down = event.buttons;
  if ((event.buttons & 3) === 3) document.exitPointerLock();
});
whileLocked("mouseup", (event) => {
  remote.down = event.buttons;
  if (event.button === 0) {
    sendInput(remote.dragging ? { singlerelease: true } : { singleclick: true });
    remote.dragging = false;
  } else sendInput(event.button === 1 ? { middleclick: true } : { rightclick: true });
});
for (const type of ["click", "contextmenu", "auxclick"]) whileLocked(type, () => {});
whileLocked("wheel", (event) => {
  if (!remote.phone) return sendInput({ scroll: true, dx: -event.deltaX, dy: -event.deltaY });
  // Android turns each scroll request into a swipe.
  if (remote.scroll * event.deltaY < 0) remote.scroll = 0;
  remote.scroll += event.deltaY;
  if (Math.abs(remote.scroll) >= 32) {
    sendInput({ scroll: true, dx: 0, dy: remote.scroll > 0 ? 500 : -500 });
    remote.scroll = 0;
  }
});
whileLocked("keydown", (event) => {
  if (event.altKey && event.code === "KeyX") return document.exitPointerLock();
  if (isModifier(event.key)) {
    remote.solo = event.key;
    return;
  }
  remote.solo = "";
  const input = specialKeys[event.key] ? { specialKey: specialKeys[event.key] } : event.key.length <= 2 ? { key: event.key } : null;
  if (!input) return;
  if (event.ctrlKey) input.ctrl = true;
  if (event.altKey) input.alt = true;
  if (event.shiftKey) input.shift = true;
  if (event.metaKey) input.super = true;
  sendInput(input);
});
whileLocked("keyup", (event) => {
  if (remote.solo === event.key) sendInput({ specialKey: specialKeys[event.key] });
  remote.solo = "";
});
$("modal").addEventListener("close", () => $("modal").classList.remove("remote"));

/* Actions that only exist here, or work differently. Returns true when handled. */
async function linuxAction(name, id) {
  if (!isDesktop) return false;
  switch (name) {
    case "copy":
      await act("copyText", { text: id });
      toast("Copied");
      return true;
    case "clipboard":
      await act("sendClipboard");
      toast("Clipboard sent to " + d.name);
      return true;
    case "sendFiles":
      await run("sendFiles");
      return true;
    case "remoteInput":
      openRemoteInput();
      return true;
    case "remoteText":
      sendRemoteText();
      return true;
    case "remoteKey":
      sendInput(id === "back" ? { specialKey: 14 } : { [id]: true });
      return true;
    case "openWeb":
      await run("openWeb");
      return true;
    case "copyWeb":
      await run("copyWeb", {}, "Private link copied");
      return true;
    case "chooseFolder":
    case "resetFolder":
      await run(name, { device: id });
      return true;
  }
  return false;
}

/* Called by the app. */
window.nearoRefresh = () => {
  if (!document.hidden) refresh();
};
window.nearoDrag = (over) => document.body.classList.toggle("drop-target", over && Boolean(d.online));
window.nearoDrop = async (paths) => {
  if (!d.online) return toast("Connect a phone to send files.");
  try {
    await run("sendPaths", { paths }, paths.length === 1 ? "Sending 1 file to " + d.name : `Sending ${paths.length} files to ${d.name}`);
  } catch (error) {
    toast(error.message);
  }
};
window.nearoOpen = async (page, device, reply) => {
  if ($("modal").open) $("modal").close();
  state.page = page;
  state.device = device || state.device;
  await refresh();
  if (reply && info.notices?.some((n) => n.id === reply && n.reply)) await action("reply", reply);
};
document.addEventListener("contextmenu", (event) => {
  if (isDesktop && !event.target.closest("input, textarea")) event.preventDefault();
});
document.addEventListener("keydown", (event) => {
  if (!isDesktop || !event.ctrlKey || $("modal").open) return;
  const index = "12345678".indexOf(event.key);
  if (event.key === ",") navigate("Settings");
  else if (index >= 0 && available(Object.keys(sections)[index])) navigate(Object.keys(sections)[index]);
  else return;
  event.preventDefault();
});
const openTarget = new URLSearchParams(location.search).get("open");
if (openTarget) {
  history.replaceState(null, "", location.pathname);
  try {
    const [page, device, reply] = JSON.parse(openTarget);
    setTimeout(() => window.nearoOpen(page, device, reply));
  } catch {}
}
