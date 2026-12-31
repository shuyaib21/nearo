"use strict";
// The app's small windows. Names come from the phone, so everything is set as text.
const make = (tag, properties = {}, ...children) => {
  const element = Object.assign(document.createElement(tag), properties);
  element.append(...children);
  return element;
};
const icon = (path) => {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  const shape = document.createElementNS("http://www.w3.org/2000/svg", "path");
  shape.setAttribute("d", path);
  svg.append(shape);
  return svg;
};
const BELL = "M6 9a6 6 0 0 1 12 0c0 6 2 7 2 7H4s2-1 2-7m4 11h4";
const CLOSE = "m6 6 12 12M18 6 6 18";
const act = (name, more = {}) =>
  fetch("/api/action", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ name, ...more }) });
const query = new URLSearchParams(location.search);

let clock;
function call(state) {
  clearInterval(clock);
  if (!state) return;
  document.body.className = state.reduceMotion ? "still" : "";
  const initials = /[a-z]/i.test(state.name) ? state.name.split(/\s+/).slice(0, 2).map((w) => w[0]).join("").toUpperCase() : "#";
  const face = make("div", { className: "face" }, state.photo ? make("img", { className: "face", src: state.photo, alt: "" }) : initials);
  if (state.phase === "talking") {
    const time = make("time");
    const tick = () => {
      const seconds = Math.max(0, Math.floor(Date.now() / 1000 - state.since));
      time.textContent = Math.floor(seconds / 60) + ":" + String(seconds % 60).padStart(2, "0");
    };
    tick();
    clock = setInterval(tick, 1000);
    const close = make("button", { ariaLabel: "Dismiss", title: "Dismiss", onclick: () => act("callDismiss") }, icon(CLOSE));
    document.body.replaceChildren(make("div", { className: "pill" }, face, make("div", {}, make("b", { textContent: state.name }), time), close));
    return;
  }
  if (!state.silenced) face.classList.add("pulse");
  const round = (title, path, onclick, disabled = false) =>
    make("button", { className: "round", onclick, disabled }, make("i", {}, icon(path)), title);
  document.body.replaceChildren(
    make(
      "div",
      { className: "card", role: "alertdialog", ariaLabel: "Incoming call" },
      face,
      make("h1", { textContent: state.name }),
      make("div", { className: "muted", textContent: state.number }),
      make("div", { className: "muted", textContent: "Incoming call on " + state.deviceName }),
      make(
        "div",
        { className: "actions" },
        round(state.silenced ? "Silenced" : "Silence", BELL, () => act("callSilence", { device: state.device }), state.silenced),
        round("Dismiss", CLOSE, () => act("callDismiss"))
      )
    )
  );
}

const start = {
  "/call": () => {
    window.nearoCall = call;
    fetch("/api/call").then((r) => r.json()).then(call);
  },
  "/ring": () => {
    const stop = make("button", { textContent: "Stop", onclick: () => act("ringStop") });
    const name = query.get("name") || "Your phone";
    document.body.append(
      make("div", { className: "ring" }, icon(BELL), make("h1", { textContent: "Ringing this computer" }), make("div", { className: "muted", textContent: name + " asked to find this computer." }), stop)
    );
    stop.focus();
    addEventListener("keydown", (event) => event.key === "Escape" && act("ringStop"));
  },
};
start[location.pathname]?.();
