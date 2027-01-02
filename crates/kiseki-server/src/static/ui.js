// Fetches the panel that the address names, and draws the charts of the first one.
"use strict";

const EVERY = 5000; // milliseconds
const WITHIN = 30000;
const main = document.getElementById("panel");
const trouble = document.getElementById("trouble");
const tabs = Array.from(document.querySelectorAll("nav a"));
let shown = ""; // the panel that is on the page
let read = ""; // when it was fetched
let next = 0;
let turn = 0; // of two answers only the one asked for last counts

function wanted() {
  const tab = tabs.find((one) => one.hash === location.hash) || tabs[0];
  return tab ? tab.hash.slice(1) : "";
}

// Nobody can copy a command from a page that changes under the mouse.
function isSelecting() {
  const marked = document.getSelection();
  return Boolean(marked && !marked.isCollapsed && main.contains(marked.anchorNode));
}

function tell(what) {
  trouble.textContent = what;
  trouble.hidden = what === "";
  main.classList.toggle("old", what !== "");
}

async function get(path) {
  const answer = await fetch(path, { cache: "no-store", signal: AbortSignal.timeout(WITHIN) });
  if (!answer.ok) {
    throw new Error(await answer.text());
  }
  return answer;
}

async function show() {
  clearTimeout(next);
  const mine = ++turn;
  const id = wanted();
  for (const tab of tabs) {
    if (tab.hash === "#" + id) {
      tab.setAttribute("aria-current", "page");
    } else {
      tab.removeAttribute("aria-current");
    }
  }
  if (id !== shown) {
    main.textContent = "Reading …";
    shown = "";
  }
  try {
    const panel = await (await get("/ui/panel/" + id)).text();
    if (mine !== turn) {
      return;
    }
    if (shown !== id || !isSelecting()) {
      const charts = shown === id ? document.getElementById("charts") : null;
      main.innerHTML = panel; // the server has escaped it, and the policy lets no script in it run
      const place = document.getElementById("charts");
      if (charts && place) {
        place.replaceWith(charts); // the old ones, until the new are drawn
      }
      shown = id;
      read = `${new Date().toISOString().slice(11, 19)} UTC`;
      tell("");
      if (place) {
        await charted(mine);
      }
    }
  } catch (error) {
    if (mine === turn) {
      const before = shown === id ? " What is below was read at " + read + "." : "";
      if (shown !== id) {
        main.textContent = "";
      }
      const why = error instanceof TypeError ? "" : " " + error.message;
      tell("This node gave no answer." + why + before);
    }
  }
  if (mine === turn) {
    next = setTimeout(again, EVERY);
  }
}

function again() {
  if (document.hidden) {
    next = setTimeout(again, EVERY);
  } else {
    show();
  }
}

const SVG = "http://www.w3.org/2000/svg";
const [WIDE, HIGH, LEFT, RIGHT, TOP, BOTTOM] = [480, 160, 58, 8, 10, 22];

function drawn(kind, attributes, text) {
  const one = document.createElementNS(SVG, kind);
  for (const [name, value] of Object.entries(attributes)) {
    one.setAttribute(name, value);
  }
  if (text !== undefined) {
    one.textContent = text;
  }
  return one;
}

function number(value) {
  const units = [[1e9, "G"], [1e6, "M"], [1e3, "k"]];
  const unit = units.find(([least]) => value >= least);
  const [least, sign] = unit || [1, ""];
  return (value / least).toFixed(value / least < 10 && value > 0 ? 1 : 0) + sign;
}

function time(ms) {
  return new Date(ms).toISOString().slice(11, 16);
}

// From counters to what they grew by in a second. Nothing where one went back, or where another
// number of nodes answered: what is added up is not the same there.
function rates(points, column) {
  return points.slice(1).map((now, index) => {
    const before = points[index];
    const grown = now[column] - before[column];
    const seconds = (now[0] - before[0]) / 1000;
    const same = now[4] === before[4] && grown >= 0 && seconds > 0;
    return { at: now[0], value: same ? grown / seconds : null };
  });
}

// One chart. `series`: name, class and column of each line.
function chart(title, points, series) {
  const lines = series.map(([name, style, column]) => ({ name, style, all: rates(points, column) }));
  const times = lines[0].all.map((point) => point.at);
  const [from, to] = [times[0], times[times.length - 1]];
  const most = Math.max(1, ...lines.flatMap((line) => line.all.map((point) => point.value || 0)));
  const x = (at) => LEFT + ((at - from) / Math.max(1, to - from)) * (WIDE - LEFT - RIGHT);
  const y = (value) => HIGH - BOTTOM - (value / most) * (HIGH - TOP - BOTTOM);
  const svg = drawn("svg", { viewBox: `0 0 ${WIDE} ${HIGH}`, role: "img", "aria-label": title });
  for (const part of [0, 0.5, 1]) {
    const at = y(most * part);
    svg.append(drawn("line", { class: "grid", x1: LEFT, x2: WIDE - RIGHT, y1: at, y2: at }));
    svg.append(drawn("text", { x: LEFT - 6, y: at + 4, "text-anchor": "end" }, number(most * part)));
  }
  svg.append(drawn("text", { x: LEFT, y: HIGH - 6 }, time(from)));
  svg.append(drawn("text", { x: WIDE - RIGHT, y: HIGH - 6, "text-anchor": "end" }, time(to)));
  for (const line of lines) {
    let path = "";
    let down = false;
    for (const point of line.all) {
      if (point.value !== null) {
        path += `${down ? "L" : "M"}${x(point.at).toFixed(1)} ${y(point.value).toFixed(1)}`;
      }
      down = point.value !== null;
    }
    svg.append(drawn("path", { class: "line " + line.style, d: path }));
  }
  const heading = document.createElement("h2");
  heading.textContent = title;
  const caption = document.createElement("figcaption");
  function say(index) {
    caption.replaceChildren(time(times[index]));
    for (const line of lines) {
      const key = document.createElement("span");
      key.className = "key " + line.style;
      const value = line.all[index].value;
      caption.append(key, `${line.name} ${value === null ? "not known" : number(value)}`);
    }
  }
  say(times.length - 1);
  const at = drawn("line", { class: "at", y1: TOP, y2: HIGH - BOTTOM, visibility: "hidden" });
  svg.append(at);
  svg.addEventListener("pointermove", (event) => {
    const box = svg.getBoundingClientRect();
    const where = ((event.clientX - box.left) / box.width) * WIDE;
    let index = 0;
    times.forEach((one, other) => {
      if (Math.abs(x(one) - where) < Math.abs(x(times[index]) - where)) {
        index = other;
      }
    });
    at.setAttribute("x1", x(times[index]));
    at.setAttribute("x2", x(times[index]));
    at.setAttribute("visibility", "visible");
    say(index);
  });
  svg.addEventListener("pointerleave", () => {
    at.setAttribute("visibility", "hidden");
    say(times.length - 1);
  });
  const figure = document.createElement("figure");
  figure.append(heading, svg, caption);
  return figure;
}

async function charted(mine) {
  const points = await (await get("/ui/history")).json();
  const place = document.getElementById("charts");
  if (mine !== turn || !place) {
    return;
  }
  if (points.length < 3) {
    place.textContent = "The charts begin half a minute after the node has started.";
    return;
  }
  place.replaceChildren(
    chart("Requests in a second", points, [["requests", "first", 1]]),
    chart("Bytes in a second", points, [["written", "first", 2], ["read", "second", 3]]),
  );
}

window.addEventListener("hashchange", show);
show();
