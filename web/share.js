// /s/<token>: a share link: the shared track or album, to listen to and download.

function h(tag, attrs, ...children) {
  const el = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs || {})) {
    if (value === null || value === undefined || value === false) continue;
    if (key.startsWith("on")) el.addEventListener(key.slice(2), value);
    else if (key === "class") el.className = value;
    else el.setAttribute(key, value === true ? "" : value);
  }
  for (const child of children.flat(Infinity)) {
    if (child === null || child === undefined || child === false) continue;
    el.append(child instanceof Node ? child : String(child));
  }
  return el;
}

const ICONS = {
  play: '<path d="M8 5.1v13.8a1 1 0 0 0 1.5.86l11-6.9a1 1 0 0 0 0-1.72l-11-6.9A1 1 0 0 0 8 5.1z" fill="currentColor"/>',
  pause: '<rect x="6" y="5" width="4" height="14" rx="1" fill="currentColor"/><rect x="14" y="5" width="4" height="14" rx="1" fill="currentColor"/>',
  prev: '<rect x="5" y="5" width="2.5" height="14" rx="1" fill="currentColor"/><path d="M19 6v12a1 1 0 0 1-1.55.83L9 13.2a1.4 1.4 0 0 1 0-2.4l8.45-5.63A1 1 0 0 1 19 6z" fill="currentColor"/>',
  next: '<rect x="16.5" y="5" width="2.5" height="14" rx="1" fill="currentColor"/><path d="M5 6v12a1 1 0 0 0 1.55.83L15 13.2a1.4 1.4 0 0 0 0-2.4L6.55 5.17A1 1 0 0 0 5 6z" fill="currentColor"/>',
  download: '<path d="M12 4v11m-5-4.5 5 5 5-5M5 20h14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>',
  note: '<path d="M9 18V6l11-2v12" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/><circle cx="6.5" cy="18" r="2.5" fill="none" stroke="currentColor" stroke-width="1.6"/><circle cx="17.5" cy="16" r="2.5" fill="none" stroke="currentColor" stroke-width="1.6"/>',
  broken: '<path d="M10 14a3.5 3.5 0 0 0 5 0l3-3a3.5 3.5 0 0 0-5-5l-1 1M14 10a3.5 3.5 0 0 0-5 0l-3 3a3.5 3.5 0 0 0 5 5l1-1M4 4l16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>',
};

function icon(name) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("class", "icon");
  svg.innerHTML = ICONS[name];
  return svg;
}

/** 3:07 */
function duration(ms) {
  if (ms == null) return "";
  const s = Math.round(ms / 1000);
  return clock(s);
}

function clock(seconds) {
  const s = Math.max(0, Math.floor(seconds || 0));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

/** "48 min", "1 h 12 min" */
function longDuration(ms) {
  const minutes = Math.round(ms / 60000);
  if (minutes < 60) return `${minutes} min`;
  return `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

const root = document.getElementById("share");
const backdrop = document.getElementById("backdrop");
const player = document.getElementById("player");
const audio = document.getElementById("audio");
const info = document.getElementById("player-info");
const cover = document.getElementById("player-cover");
const toggleButton = document.getElementById("player-toggle");
const prevButton = document.getElementById("player-prev");
const nextButton = document.getElementById("player-next");
const progress = document.getElementById("player-progress");
const timeText = document.getElementById("player-time");
const lengthText = document.getElementById("player-length");

function showError(title, detail) {
  document.title = "Acetate";
  root.replaceChildren(h("section", { class: "share-error" },
    h("div", { class: "share-error-icon" }, icon("broken")),
    h("h1", {}, title),
    h("p", { class: "muted" }, detail)));
}

async function start(token) {
  const response = await fetch(`/api/share/${token}`).catch(() => null);
  if (!response?.ok) {
    if (response?.status === 429) showError("Too many tries", "Wait a minute, then reload the page.");
    else if (response) showError("This link doesn't work", "It may have been revoked, or it expired.");
    else showError("Can't reach the server", "Check your connection, then reload the page.");
    return;
  }
  show(token, await response.json());
}

function show(token, share) {
  const base = `/api/share/${token}`;
  const coverSrc = (id) => (id ? `${base}/covers/${id}` : null);
  const tracks = share.tracks;
  const isAlbum = share.kind === "album";
  let current = -1;

  document.title = share.artist ? `${share.title} · ${share.artist}` : share.title;
  const art = coverSrc(share.cover_id);
  if (art) {
    backdrop.style.backgroundImage = `url("${art}")`;
    backdrop.classList.add("on");
  }

  // ---- Playing ----

  // The play/pause icons of the track rows, shown on hover: pause on the one playing.
  const playIcons = [];
  const rows = [];
  const playButton = h("button", { class: "button primary", onclick: () => toggle() });
  const setPlaying = (playing) => {
    document.body.classList.toggle("playing", playing);
    toggleButton.replaceChildren(icon(playing ? "pause" : "play"));
    toggleButton.setAttribute("aria-label", playing ? "Pause" : "Play");
    playButton.replaceChildren(icon(playing ? "pause" : "play"), playing ? "Pause" : "Play");
    playIcons.forEach((el, j) => el.replaceChildren(icon(playing && j === current ? "pause" : "play")));
  };

  const load = (i) => {
    const t = tracks[i];
    if (!t) return;
    current = i;
    audio.src = `${base}/tracks/${t.id}/stream`;
    audio.play().catch((err) => {
      // Stopped by the browser (autoplay rules) or by loading another track: not a failure.
      if (err.name !== "AbortError" && err.name !== "NotAllowedError") playerMessage(`Can't play: ${err.message}`);
    });
    info.replaceChildren(h("div", { class: "player-title" }, t.title), h("div", { class: "muted player-artist" }, t.artist_display));
    const trackArt = coverSrc(t.cover_id ?? share.cover_id);
    cover.hidden = !trackArt;
    if (trackArt) cover.src = trackArt;
    lengthText.textContent = duration(t.duration_ms) || "0:00";
    progress.max = (t.duration_ms ?? 0) / 1000;
    progress.value = 0;
    paintProgress();
    hasError = false;
    updatePrev();
    nextButton.disabled = i === tracks.length - 1;
    rows.forEach((row, j) => row.classList.toggle("current", j === i));
    setPlaying(!audio.paused);
    player.hidden = false;

    if ("mediaSession" in navigator && "MediaMetadata" in window) {
      navigator.mediaSession.metadata = new MediaMetadata({
        title: t.title,
        artist: t.artist_display,
        album: isAlbum ? share.title : "",
        artwork: trackArt ? [{ src: new URL(trackArt, location.href).href }] : [],
      });
    }
  };
  let hasError = false;
  const updatePrev = () => {
    prevButton.disabled = current <= 0 && audio.currentTime <= 3;
  };
  const toggle = () => {
    if (current < 0) load(0);
    else if (hasError) load(current);
    else if (audio.paused) audio.play().catch(() => {});
    else audio.pause();
  };
  const playAt = (i) => (i === current ? toggle() : load(i));
  const step = (by) => {
    const i = current + by;
    if (i >= 0 && i < tracks.length) load(i);
  };
  const playerMessage = (text) => info.replaceChildren(h("div", { class: "error" }, text));

  audio.addEventListener("play", () => setPlaying(true));
  audio.addEventListener("pause", () => setPlaying(false));
  audio.addEventListener("ended", () => {
    if (current < tracks.length - 1) load(current + 1);
    else setPlaying(false);
  });
  audio.addEventListener("error", () => {
    if (audio.getAttribute("src")) {
      hasError = true;
      setPlaying(false);
      playerMessage("This track can't be played right now.");
    }
  });
  audio.addEventListener("durationchange", () => {
    if (Number.isFinite(audio.duration)) {
      progress.max = audio.duration;
      lengthText.textContent = clock(audio.duration);
    }
  });
  audio.addEventListener("timeupdate", () => {
    updatePrev();
    if (seeking) return;
    progress.value = audio.currentTime;
    timeText.textContent = clock(audio.currentTime);
    paintProgress();
  });
  let seeking = false;
  const commitSeek = () => {
    if (!seeking) return;
    seeking = false;
    audio.currentTime = Number(progress.value);
    updatePrev();
  };
  progress.addEventListener("pointerdown", () => (seeking = true));
  progress.addEventListener("pointerup", commitSeek);
  progress.addEventListener("pointercancel", () => (seeking = false));
  progress.addEventListener("change", () => {
    seeking = false;
    audio.currentTime = Number(progress.value);
    updatePrev();
  });
  progress.addEventListener("input", () => {
    timeText.textContent = clock(progress.value);
    paintProgress();
  });
  function paintProgress() {
    const max = Number(progress.max) || 0;
    progress.style.setProperty("--done", `${max ? (Number(progress.value) / max) * 100 : 0}%`);
  }
  const prevOrRestart = () => (audio.currentTime > 3 ? (audio.currentTime = 0) : step(-1));
  toggleButton.addEventListener("click", toggle);
  prevButton.addEventListener("click", prevOrRestart);
  nextButton.addEventListener("click", () => step(1));
  prevButton.hidden = nextButton.hidden = !isAlbum;
  prevButton.replaceChildren(icon("prev"));
  nextButton.replaceChildren(icon("next"));

  if ("mediaSession" in navigator) {
    const handlers = {
      play: () => toggle(),
      pause: () => audio.pause(),
      previoustrack: isAlbum ? prevOrRestart : null,
      nexttrack: isAlbum ? () => step(1) : null,
      seekto: (details) => (audio.currentTime = details.seekTime),
    };
    for (const [action, handler] of Object.entries(handlers)) {
      try { navigator.mediaSession.setActionHandler(action, handler); } catch { /* not supported here */ }
    }
  }

  // Space plays and pauses, the arrows skip 5 seconds: unless an input has focus (or
  // Space is pressed on a focused button/link, which activates that control).
  document.addEventListener("keydown", (e) => {
    if (e.ctrlKey || e.metaKey || e.altKey || e.target.closest("input, textarea, select")) return;
    if (e.key === " ") {
      if (e.target.closest("button, a")) return;
      toggle();
    } else if (e.key === "ArrowRight" && current >= 0) audio.currentTime += 5;
    else if (e.key === "ArrowLeft" && current >= 0) audio.currentTime -= 5;
    else return;
    e.preventDefault();
  });

  // ---- The page ----

  const total = tracks.reduce((sum, t) => sum + (t.duration_ms ?? 0), 0);
  const facts = isAlbum
    ? ["Album", `${tracks.length} track${tracks.length === 1 ? "" : "s"}`, total ? longDuration(total) : null]
    : ["Track", duration(tracks[0]?.duration_ms)];
  // Only a link that plays copies says their quality. One that gives the stored files says
  // nothing: they're whatever was uploaded, which isn't the same as an og file (marked below).
  const qualityText = [share.original ? null : `Opus · ${share.kbps} kbps`, isAlbum ? "downloads as one .zip" : null]
    .filter(Boolean)
    .join(" · ");
  const qualityLabel = qualityText.charAt(0).toUpperCase() + qualityText.slice(1);
  const qualityLine = h("p", { class: "quality muted" }, qualityLabel);
  let packNoticeTimer = null;
  const ogMark = (t) => (t.og_file ? h("span", { class: "og", title: "An original file: the file as the artist named it" }, "OG") : null);

  const hero = h("section", { class: "hero" },
    art
      ? h("img", { class: "cover", src: art, alt: "" })
      : h("div", { class: "cover placeholder" }, icon("note")),
    h("div", { class: "hero-text" },
      h("div", { class: "eyebrow" }, facts.filter(Boolean).join(" · "), isAlbum ? null : ogMark(tracks[0])),
      h("h1", {}, share.title),
      share.artist ? h("p", { class: "artist" }, share.artist) : null,
      h("div", { class: "actions" },
        tracks.length ? playButton : null,
        h("a", {
          class: "button",
          href: `${base}/download`,
          download: true,
          onclick: () => {
            if (isAlbum) {
              qualityLine.textContent = "Packing the album into a .zip: the download starts when it's ready.";
              clearTimeout(packNoticeTimer);
              packNoticeTimer = setTimeout(() => { qualityLine.textContent = qualityLabel; }, 8000);
            }
          },
        }, icon("download"), "Download")),
      qualityText ? qualityLine : null));

  let list = null;
  if (isAlbum) {
    const severalDiscs = tracks.some((t) => (t.disc_number ?? 1) > 1);
    let disc = null;
    list = h("ol", { class: "tracks" });
    tracks.forEach((t, i) => {
      if (severalDiscs && (t.disc_number ?? 1) !== disc) {
        disc = t.disc_number ?? 1;
        list.append(h("li", { class: "disc muted" }, `Disc ${disc}`));
      }
      const playIcon = h("span", { class: "hover-icon" }, icon("play"));
      playIcons.push(playIcon);
      const row = h("li", { class: "track" },
        h("button", { class: "track-main", onclick: () => playAt(i), "aria-label": `Play ${t.title}` },
          h("span", { class: "num" },
            h("span", { class: "n" }, t.track_number ?? i + 1),
            playIcon,
            h("span", { class: "bars", "aria-hidden": "true" }, h("i"), h("i"), h("i"))),
          h("span", { class: "track-text" },
            h("span", { class: "track-line" }, h("span", { class: "track-title" }, t.title), ogMark(t)),
            t.artist_display && t.artist_display !== share.artist ? h("span", { class: "track-artist muted" }, t.artist_display) : null),
          h("span", { class: "time muted" }, duration(t.duration_ms))),
        h("a", {
          class: "icon-button",
          href: `${base}/tracks/${t.id}/download`,
          download: true,
          title: "Download this track",
          "aria-label": `Download ${t.title}`,
        }, icon("download")));
      rows.push(row);
      list.append(row);
    });
  }

  setPlaying(false);
  root.replaceChildren(...[hero, list].filter(Boolean));
}

const match = location.pathname.match(/^\/s\/([0-9a-f]+)$/);
if (match) start(match[1]);
else showError("This isn't a link Acetate knows", "Check that the whole link was copied.");
