// Se ejecuta antes que la página en cada navegación. __RG_CSS__ lo sustituye Rust.
(() => {
  // Va después de `media-bridge.js`, que ya dejó `window.__rg`: este se monta
  // encima (MusicKit) y usa el puente de respaldo.
  if (window.top !== window || window.__rgShell) return;
  window.__rgShell = true;
  const bridge = window.__rg || null;

  // Hoja construida: no la bloquea la CSP de la página y no toca el DOM.
  let sheet = null;
  try {
    sheet = new CSSStyleSheet();
    sheet.replaceSync(__RG_CSS__);
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
  } catch (_) {}

  // Color de acento elegido en los ajustes. Cambia el del tema (la primera
  // regla), así el theme.css del usuario, que va después, sigue mandando. Se
  // guarda para las recargas junto a la marca de esta ventana (color@momento).
  const BAKED_ACCENT = __RG_ACCENT__;
  const paintAccent = (c) => {
    const rule = sheet && [...sheet.cssRules].find((r) => r.style && r.style.getPropertyValue("--rg-accent"));
    if (rule && /^#[0-9a-f]{6}$/.test(c)) rule.style.setProperty("--rg-accent", c);
  };
  try {
    const [c, over] = (localStorage.getItem("rg-accent") || "").split("|");
    if (c && over === BAKED_ACCENT) paintAccent(c);
  } catch (_) {}

  // Ventana sin foco u oculta => se pausan animaciones y vídeos mudos
  // (las carátulas animadas); el audio no se toca.
  const paused = new Set();
  const setIdle = (idle) => {
    const root = document.documentElement;
    if (!root) return;
    root.classList.toggle("rg-idle", idle);
    if (idle) {
      for (const v of document.querySelectorAll("video")) {
        if (v.muted && !v.paused) {
          v.pause();
          paused.add(v);
        }
      }
    } else {
      for (const v of paused) if (v.isConnected) v.play().catch(() => {});
      paused.clear();
    }
  };
  addEventListener("blur", () => setIdle(true));
  addEventListener("focus", () => setIdle(false));
  document.addEventListener("visibilitychange", () => setIdle(document.hidden || !document.hasFocus()));

  // Controles para el menú de la bandeja.
  const kit = () => {
    try {
      return window.MusicKit && window.MusicKit.getInstance();
    } catch (_) {
      return null;
    }
  };
  // Lo que hay en "Destacar", en el orden de la barra lateral. Rust solo
  // recibe los nombres; al pulsar uno en la bandeja pide la posición.
  let pins = [];
  window.__rg = {
    hasBridge: true,
    cmd(name) {
      const m = kit();
      // MusicKit aún sin cargar (o recreándose): lo hace el puente.
      if (!m) return bridge && bridge.cmd(name);
      if (name === "toggle") return m.isPlaying ? m.pause() : m.play();
      if (name === "next") return m.skipToNextItem();
      if (name === "prev") return m.skipToPreviousItem();
    },
    // La barra de posición del mezclador: Apple Music no atiende el "seek"
    // de los controles multimedia de Windows, así que va directo a MusicKit.
    seek(secs) {
      const m = kit();
      if (m && typeof m.seekToTime === "function") {
        Promise.resolve(m.seekToTime(secs)).catch(() => {});
        return;
      }
      if (bridge) return bridge.seek(secs);
      const media = document.querySelector("audio, video");
      if (media) media.currentTime = secs;
    },
    playPin(i) {
      const m = kit();
      const p = pins[i];
      if (!m || !p) return;
      m.setQueue({ [p.kind]: p.id, startPlaying: true }).catch(() => {});
    },
    // Rust avisa cuando "Always on top" cambia desde la bandeja.
    setOnTop(on) {
      showOnTop(on);
    },
    // Rust avisa cuando el estilo del widget cambia (bandeja, ajustes o
    // Ctrl + rueda): "classic", "dynamic" o "v2" (o true/false, como antes).
    setAccent(c) {
      paintAccent(c);
      try {
        localStorage.setItem("rg-accent", `${c}|${BAKED_ACCENT}`);
      } catch (_) {}
      wave.kick();
    },
    setDynamic(on) {
      setStyle(on);
    },
  };

  // La lista sale de la API de la biblioteca (la misma que usa la página).
  // Se vuelve a pedir solo cuando cambia lo que se ve en Destacar.
  let pinsKey = null;
  let pinsSent = null;
  let pinsWait = 0;
  const loadPins = async () => {
    const m = kit();
    if (!m || !m.isAuthorized) {
      // MusicKit aún cargando (o sin sesión): se reintenta un rato.
      if (pinsWait++ < 40) setTimeout(loadPins, 3000);
      return;
    }
    pinsWait = 0;
    try {
      const r = await m.api.music("/v1/me/library/pins");
      pins = ((r && r.data && r.data.data) || [])
        .map((d) => {
          const at = d.attributes || {};
          const pp = at.playParams || {};
          return { name: at.name || "", kind: pp.kind, id: pp.id };
        })
        .filter((p) => p.name && p.id && ["playlist", "album", "song", "station"].includes(p.kind));
    } catch (_) {
      return;
    }
    const names = pins.map((p) => p.name);
    const key = JSON.stringify(names);
    if (key === pinsSent) return;
    pinsSent = key;
    try {
      const ipc = window.__TAURI_INTERNALS__;
      if (ipc) ipc.invoke("pins", { names }).catch(() => {});
    } catch (_) {}
  };
  // La página cambia el DOM sin parar: como mucho una comprobación por segundo.
  let pinsCheck = 0;
  const watchPins = () => {
    if (pinsCheck) return;
    pinsCheck = setTimeout(() => {
      pinsCheck = 0;
      const folder = document.querySelector('[data-testid="library.pins.folder"]');
      const li = folder && folder.closest("li");
      const key = li ? li.textContent : "";
      if (key === pinsKey) return;
      pinsKey = key;
      loadPins();
    }, 1000);
  };
  new MutationObserver(watchPins).observe(document, { childList: true, subtree: true });

  // Ventana sin barra de título: botones propios arriba a la derecha y la
  // franja superior de la página sirve para arrastrar (doble clic = maximizar).
  // Rust contesta si "Always on top" está activo: así la chincheta siempre
  // dice la verdad, también tras recargar la página.
  const ctl = (action) => {
    try {
      const ipc = window.__TAURI_INTERNALS__;
      if (ipc) ipc.invoke("window_ctl", { action }).then(showOnTop, () => {});
    } catch (_) {}
  };
  let pin = null;
  let onTop = false;
  function showOnTop(on) {
    onTop = on === true;
    if (!pin) return;
    pin.textContent = onTop ? "\uE842" : "\uE718"; // chincheta llena / vacía
    pin.title = onTop ? "Stop keeping on top" : "Always on top";
    pin.setAttribute("aria-pressed", String(onTop));
  }
  const DRAG_H = 32;
  let host = null;
  const mountChrome = () => {
    if (host && host.isConnected) return;
    host = document.createElement("div");
    host.style.cssText = "position:fixed;top:0;right:0;z-index:2147483647;display:flex;";
    // Shadow DOM: los estilos de Apple no le afectan y viceversa.
    const root = host.attachShadow({ mode: "closed" });
    const css = new CSSStyleSheet();
    css.replaceSync(`
      button { all: unset; width: 46px; height: ${DRAG_H}px; display: grid; place-items: center;
        font: 10px "Segoe Fluent Icons", "Segoe MDL2 Assets"; color: rgba(255,255,255,.85); }
      button:hover { background: rgba(255,255,255,.08); }
      button:active { background: rgba(255,255,255,.05); }
      button.x:hover { background: #c42b1c; color: #fff; }
      button.x:active { background: #b22a1b; }
      button.pin[aria-pressed="true"] { color: var(--rg-accent, #ff4d6d); }
    `);
    root.adoptedStyleSheets = [css];
    const btn = (action, glyph, label, cls) => {
      const b = document.createElement("button");
      b.textContent = glyph;
      b.title = label;
      b.setAttribute("aria-label", label);
      if (cls) b.className = cls;
      b.addEventListener("click", () => ctl(action));
      root.append(b);
      return b;
    };
    pin = btn("on_top", "\uE718", "Always on top", "pin");
    showOnTop(onTop);
    ctl("state");
    btn("minimize", "", "Minimize");
    const max = btn("maximize", "", "Maximize");
    btn("close", "", "Close", "x");
    const sync = () => {
      const full = outerWidth >= screen.availWidth && outerHeight >= screen.availHeight;
      max.textContent = full ? "" : "";
      max.title = full ? "Restore" : "Maximize";
    };
    addEventListener("resize", sync);
    sync();
    document.documentElement.append(host);
  };
  if (document.documentElement) mountChrome();
  document.addEventListener("DOMContentLoaded", mountChrome);
  document.addEventListener(
    "mousedown",
    (e) => {
      if (e.button !== 0 || e.clientY >= DRAG_H || e.target === host) return;
      const t = e.target instanceof Element ? e.target : null;
      if (t && t.closest("a,button,input,textarea,select,label,[role=button],[role=link],[role=slider],[contenteditable]")) return;
      e.preventDefault();
      ctl(e.detail === 2 ? "maximize" : "drag");
    },
    true,
  );

  // "Sonando ahora" para el widget de la barra de tareas (lo dibuja Rust).
  // Todo por eventos, nada de sondeo:
  // - play/pausa: eventos del propio <audio>/<video> (capturados en document,
  //   no dependen de MusicKit, que a veces recrea su reproductor);
  // - título/artista/carátula: MusicKit si está, si no la Media Session, y se
  //   vuelve a leer cada vez que la página cambia navigator.mediaSession.metadata.
  let last = "";
  let playing = false;
  const send = (msg) => {
    const key = JSON.stringify(msg);
    if (key === last) return;
    last = key;
    try {
      const ipc = window.__TAURI_INTERNALS__;
      if (ipc) ipc.invoke("now_playing", msg).catch(() => {});
    } catch (_) {}
  };
  const report = () => {
    const m = kit();
    const it = m && m.nowPlayingItem;
    const at = (it && it.attributes) || {};
    const meta = navigator.mediaSession && navigator.mediaSession.metadata;
    const title = (it && it.title) || at.name || (meta && meta.title) || "";
    const artist = (it && it.artistName) || at.artistName || (meta && meta.artist) || "";
    let art = "";
    const tpl = (it && it.artwork && it.artwork.url) || (at.artwork && at.artwork.url);
    if (tpl) art = tpl.replace("{w}", "96").replace("{h}", "96").replace("{f}", "jpg");
    else if (meta && meta.artwork && meta.artwork.length) art = meta.artwork[meta.artwork.length - 1].src;
    tint((it && it.artwork) || at.artwork);
    wave.song(title);
    wave.kick();
    // Posición y duración para la barra de progreso del widget.
    const pos = (m && m.currentPlaybackTime) || 0;
    const dur = (m && m.currentPlaybackDuration) || 0;
    send({ playing: playing && !!title, title, artist, art, pos, dur });
  };

  // Color dinámico de la barra del reproductor (la píldora de abajo), como el
  // reproductor de One UI: Apple ya da los colores de cada carátula
  // (bgColor, textColor1-4), así que no hace falta leer la imagen. El CSS
  // (theme.css, `html.rg-art`) los usa y los funde al cambiar de canción.
  const hsl = (hex) => {
    const n = parseInt(hex, 16);
    if (!/^[0-9a-f]{6}$/i.test(hex) || Number.isNaN(n)) return null;
    const r = (n >> 16) / 255, g = ((n >> 8) & 255) / 255, b = (n & 255) / 255;
    const max = Math.max(r, g, b), min = Math.min(r, g, b), d = max - min;
    const l = (max + min) / 2;
    const s = d === 0 ? 0 : d / (1 - Math.abs(2 * l - 1));
    let h = 0;
    if (d) h = max === r ? ((g - b) / d) % 6 : max === g ? (b - r) / d + 2 : (r - g) / d + 4;
    return { h: (h * 60 + 360) % 360, s, l, c: d };
  };
  const css = (c) => `hsl(${c.h.toFixed(0)} ${(c.s * 100).toFixed(0)}% ${(c.l * 100).toFixed(0)}%)`;
  let lastTint = "";
  const tint = (artwork) => {
    const root = document.documentElement;
    if (!root) return;
    const list = artwork
      ? [artwork.bgColor, artwork.textColor1, artwork.textColor2, artwork.textColor3, artwork.textColor4]
          .filter(Boolean)
          .map(hsl)
          .filter(Boolean)
      : [];
    const key = list.map(css).join();
    if (key === lastTint) return;
    lastTint = key;
    if (!list.length) {
      root.classList.remove("rg-art");
      wave.colors([]);
      return;
    }
    // Fondo: el color de fondo de la carátula, oscurecido para que el texto
    // blanco se lea siempre.
    const bg = { ...list[0] };
    bg.l = Math.min(bg.l, 0.2);
    bg.s = Math.min(bg.s, 0.65);
    // Acento: el más vivo de los cinco, aclarado para destacar sobre el fondo.
    const vivid = list.reduce((a, b) => (b.c > a.c ? b : a));
    const st = root.style;
    st.setProperty("--rg-art-bg", css(bg));
    if (vivid.c > 0.12) {
      st.setProperty("--rg-art-accent", css({ ...vivid, s: Math.max(vivid.s, 0.55), l: Math.min(Math.max(vivid.l, 0.62), 0.74) }));
    } else {
      st.setProperty("--rg-art-accent", "var(--rg-accent)");
    }
    // Cinco colores para las olas: los de Apple, vivos y claros para que se
    // vean sobre el fondo oscuro; los grises, color crema. El último (el más
    // claro) es la cuña de debajo.
    const waves = list
      .map((c) =>
        c.c > 0.08
          ? { ...c, s: Math.max(c.s, 0.5), l: Math.min(Math.max(c.l, 0.55), 0.78) }
          : { h: vivid.h, s: 0.45, l: 0.86, c: 0 },
      )
      .sort((a, b) => a.l - b.l);
    while (waves.length < 5) waves.push({ ...waves[waves.length - 1], h: (waves[waves.length - 1].h + 35) % 360 });
    wave.colors(waves.map(css));
    root.classList.add("rg-art");
    wave.kick();
    // Los colores de Apple a veces son solo grises; los de verdad se sacan de
    // los píxeles de la carátula (como hace One UI) y sustituyen a estos.
    if (artwork.url) sample(artwork.url, key);
  };

  // Lee la carátula en pequeño (32 px) y saca hasta cinco tonos vivos:
  // histograma de tonos pesado por lo vivo que es cada píxel.
  const sample = async (tpl, key) => {
    try {
      const url = tpl.replace("{w}", "32").replace("{h}", "32").replace("{f}", "jpg");
      const res = await fetch(url, { mode: "cors" });
      const bmp = await createImageBitmap(await res.blob());
      const c = new OffscreenCanvas(32, 32);
      const g = c.getContext("2d");
      g.drawImage(bmp, 0, 0, 32, 32);
      const d = g.getImageData(0, 0, 32, 32).data;
      if (key !== lastTint) return; // ya cambió de canción
      const BINS = 24;
      const acc = Array.from({ length: BINS }, () => [0, 0, 0, 0]);
      let light = [0, 0, 0, 0];
      for (let i = 0; i < d.length; i += 4) {
        const r = d[i] / 255, gg = d[i + 1] / 255, b = d[i + 2] / 255;
        const max = Math.max(r, gg, b), min = Math.min(r, gg, b), dd = max - min;
        const sat = max ? dd / max : 0;
        if (max > 0.75 && sat < 0.25) light = [light[0] + 1, light[1] + r, light[2] + gg, light[3] + b];
        if (max < 0.18 || sat < 0.22) continue;
        let hue = 0;
        if (dd) hue = max === r ? ((gg - b) / dd) % 6 : max === gg ? (b - r) / dd + 2 : (r - gg) / dd + 4;
        hue = (hue * 60 + 360) % 360;
        const wgt = sat * sat * max;
        const k = Math.min(BINS - 1, Math.floor((hue / 360) * BINS));
        acc[k][0] += wgt;
        acc[k][1] += r * wgt;
        acc[k][2] += gg * wgt;
        acc[k][3] += b * wgt;
      }
      const hex = (r, gg, b) =>
        [r, gg, b].map((v) => Math.round(Math.min(1, Math.max(0, v)) * 255).toString(16).padStart(2, "0")).join("");
      const picked = [];
      const order = acc.map((a, i) => i).sort((a, b) => acc[b][0] - acc[a][0]);
      for (const i of order) {
        if (acc[i][0] < 0.4 || picked.length >= 4) break;
        if (picked.some((j) => Math.min(Math.abs(i - j), BINS - Math.abs(i - j)) < 2)) continue;
        picked.push(i);
      }
      if (!picked.length) return; // gris de verdad: se quedan los de Apple
      const tones = picked.map((i) => hsl(hex(acc[i][1] / acc[i][0], acc[i][2] / acc[i][0], acc[i][3] / acc[i][0])));
      const cream = light[0] > 20 ? hsl(hex(light[1] / light[0], light[2] / light[0], light[3] / light[0])) : null;
      const waves = tones.map((c) => ({ ...c, s: Math.max(c.s, 0.7), l: Math.min(Math.max(c.l, 0.52), 0.66) }));
      while (waves.length < 4) {
        const last = waves[waves.length - 1];
        waves.push({ ...last, h: (last.h + 28) % 360, l: Math.min(0.8, last.l + 0.08) });
      }
      waves.push(cream ? { ...cream, l: Math.max(cream.l, 0.82) } : { ...waves[0], s: 0.5, l: 0.86 });
      wave.colors(waves.map(css));
      document.documentElement.style.setProperty("--rg-art-accent", css(waves[0]));
      wave.kick();
    } catch (_) {}
  };

  // Estilo del widget, que sigue también esta barra: "classic" (la de
  // antes), "dynamic" (colores de la carátula + olas) o "v2" (Pro: olas
  // rellenas con crestas blancas). Rust pone el valor de los ajustes en __RG_DYNAMIC__
  // al crear la ventana y avisa con __rg.setDynamic al cambiarlo. Se guarda
  // aquí para las recargas junto al valor de Rust sobre el que se puso: si
  // Rust trae otro distinto, el suyo es más nuevo y gana.
  const BAKED = __RG_DYNAMIC__;
  // "v1" ya no existe: pasa a "v2".
  const norm = (v) => (v === "v1" ? "v2" : v === true ? "dynamic" : v === false ? "classic" : ["classic", "dynamic", "v2"].includes(v) ? v : "dynamic");
  let style = (() => {
    try {
      const [v, over] = (localStorage.getItem("rg-style") || "").split("|");
      if (v && over === norm(BAKED)) return norm(v);
    } catch (_) {}
    return norm(BAKED);
  })();
  let dynamic = style !== "classic";
  const markDynamic = () => {
    const root = document.documentElement;
    if (!root) return;
    root.classList.toggle("rg-dyn", dynamic);
  };
  const setStyle = (v) => {
    style = norm(v);
    dynamic = style !== "classic";
    try {
      localStorage.setItem("rg-style", `${style}|${norm(BAKED)}`);
    } catch (_) {}
    markDynamic();
    wave.kick();
  };
  markDynamic();
  document.addEventListener("DOMContentLoaded", markDynamic);

  // Barra de progreso ondulada, como el reproductor de One UI 9: sobre lo ya
  // escuchado hay cinco "olas" translúcidas, cada una de un color de la
  // carátula, que suben, bajan y se mueven por separado, encima de una cuña
  // que engorda hacia el círculo. Se dibuja en un <canvas> encima de la barra
  // de Apple (que se queda debajo, invisible, para arrastrar y saltar).
  // Solo hay animación sonando y con la ventana a la vista; sin foco, las
  // olas se congelan y solo avanza el progreso, dos veces por segundo.
  const wave = (() => {
    const MAX_H = 13; // alto máximo de las olas sobre la línea (px)
    const LAYERS = 5;
    let cv = null;
    let ctx = null;
    let timer = 0;
    let raf = 0;
    let amp = 0; // 0 = línea plana, 1 = olas enteras
    let lastT = 0;
    let busyUntil = 0; // sigue pintando un rato tras un cambio (fundidos)
    let colors = []; // colores de las olas (de la carátula); vacío = acento
    let rnd = 1;
    let lastSong = null;
    const random = () => {
      rnd = (rnd * 16807) % 2147483647;
      return rnd / 2147483647;
    };
    // Cada ola: dos senos lentos a lo largo de lo escuchado (f, ciclos; p,
    // fase; v, cuánto corre la fase por segundo) y un alto que respira
    // despacio. Cambian de forma sin saltos, como en One UI.
    const HEIGHT = [1, 0.86, 0.74, 0.62, 0.5];
    const layers = HEIGHT.map((h) => ({ f: [1, 2], p: [0, 0], v: [0.6, -0.4], h, b: 0, bv: 0.8 }));
    const reseed = () => {
      layers.forEach((l, i) => {
        const sign = i % 2 ? -1 : 1;
        l.f = [1.2 + 1.2 * random(), 2.8 + 1.8 * random()];
        l.p = [Math.PI * 2 * random(), Math.PI * 2 * random()];
        l.v = [sign * (1.6 + 1.6 * random()), -sign * (1.0 + 1.2 * random())];
        l.b = Math.PI * 2 * random();
        l.bv = 2.5 + 3 * random();
      });
    };
    reseed();
    // Estilo Pro: las mismas olas rellenas del widget y del mezclador
    // (`swell.rs`): detrás, altas, del color de la canción y grises; delante,
    // blancas, más bajas y más lentas. [blanco, alfa, alto, suelo, separación,
    // velocidad, inicio].
    let swellT = 0;
    const SWELL = [
      [1, 0.3, 0.95, 0, 0.58, 0.33, 0],
      [0, 0.88, 1, 0, 0.62, 0.33, 0.55],
      [0.75, 0.38, 0.72, 0, 0.47, 0.29, 0.35],
      [1, 0.35, 0.62, 0, 0.4, 0.26, 0.8],
      [0.94, 0.95, 0.56, 0.22, 0.29, 0.2, 0.1],
    ];
    const swellAt = ([, , height, floor, gap, speed, start], u, span) => {
      const run = (start + (swellT * speed) / gap) % 5;
      const x = u / Math.max(gap, 26 / Math.max(1, span)) - run;
      const crest = Math.pow(0.5 + 0.5 * Math.cos(Math.PI * 2 * x), 1.35);
      const vary = 0.86 + 0.14 * Math.sin(Math.PI * 2 * x * 0.4 + gap * 20);
      const env = Math.pow(Math.max(0, Math.sin(Math.PI * Math.pow(u, 0.9))), 1.15);
      return Math.min(MAX_H, span * 0.16) * height * (floor + (1 - floor) * crest * vary) * 0.85 * env;
    };
    const at = (l, u) =>
      (0.5 + 0.5 * Math.sin(Math.PI * 2 * l.f[0] * u + l.p[0])) * (0.65 + 0.35 * Math.sin(Math.PI * 2 * l.f[1] * u + l.p[1]));

    const progress = () => {
      const host = document.querySelector("amp-playback-controls-progress");
      const input = host && host.shadowRoot && host.shadowRoot.querySelector("input[type=range]");
      if (input && +input.max > 0) return Math.min(1, Math.max(0, +input.value / +input.max));
      const m = kit();
      if (m && m.currentPlaybackDuration > 0) return Math.min(1, m.currentPlaybackTime / m.currentPlaybackDuration);
      return 0;
    };
    // El <canvas> vive dentro de la barra de Apple; si la página la vuelve a
    // crear (cambio de canción, de vista), se engancha a la nueva.
    const attach = () => {
      const host = document.querySelector(".player-lcd__progress");
      if (!host) return false;
      if (cv && cv.parentNode === host) return true;
      if (cv) cv.remove();
      cv = document.createElement("canvas");
      cv.className = "rg-wave";
      cv.setAttribute("aria-hidden", "true");
      host.appendChild(cv);
      ctx = cv.getContext("2d");
      return !!ctx;
    };
    const accent = () => {
      const s = getComputedStyle(document.documentElement);
      const art = document.documentElement.classList.contains("rg-art");
      return (art && s.getPropertyValue("--rg-art-accent").trim()) || s.getPropertyValue("--rg-accent").trim() || "#ff4d6d";
    };
    const smooth = (a, b, x) => {
      const k = Math.min(1, Math.max(0, (x - a) / (b - a)));
      return k * k * (3 - 2 * k);
    };

    // Mezcla dos colores CSS (#rrggbb o rgb()) con k de 0 a 1.
    // Cualquier color CSS (hsl(), nombres...) pasa por el lienzo, que lo
    // devuelve como #rrggbb o rgba().
    const rgbOf = (c) => {
      ctx.fillStyle = "#000";
      ctx.fillStyle = c;
      const m = /^#([0-9a-f]{6})$/i.exec(String(ctx.fillStyle).trim());
      if (m) return [0, 2, 4].map((i) => parseInt(m[1].slice(i, i + 2), 16));
      const n = String(ctx.fillStyle).match(/[\d.]+/g);
      return n ? n.slice(0, 3).map(Number) : [255, 77, 109];
    };
    const mixed = (a, b, k, alpha = 1) => {
      const p = rgbOf(a);
      const q = rgbOf(b);
      const c = p.map((v, i) => Math.round(v + (q[i] - v) * k));
      return `rgba(${c[0]},${c[1]},${c[2]},${alpha})`;
    };

    const drawSwell = (x0, x, base, pal) => {
      const main = pal[0];
      const w = cv.clientWidth;
      const r = 4.2; // punto y aro caben justos bajo la línea
      const line = 4;
      ctx.lineCap = "round";
      ctx.lineWidth = line;
      // Lo que falta: igual de gruesa, tras un hueco.
      const from = x + r + 3.5 + line / 2;
      if (from < w - 1 - line / 2) {
        ctx.strokeStyle = mixed(main, "#ffffff", 0.7, 0.42);
        ctx.beginPath();
        ctx.moveTo(from, base);
        ctx.lineTo(w - 1 - line / 2, base);
        ctx.stroke();
      }
      const span = x - x0;
      if (amp > 0.01 && span > 4) {
        const n = Math.ceil(span);
        for (const l of SWELL) {
          ctx.beginPath();
          ctx.moveTo(x0, base);
          for (let i = 0; i <= n; i++) {
            const u = i / n;
            ctx.lineTo(x0 + span * u, base - line * 0.4 * Math.min(1, (u * span) / line) - amp * swellAt(l, u, span));
          }
          ctx.lineTo(x, base);
          ctx.closePath();
          ctx.fillStyle = mixed(main, "#ffffff", l[0], l[1]);
          ctx.fill();
        }
      }
      ctx.strokeStyle = main;
      ctx.lineWidth = line;
      ctx.beginPath();
      ctx.moveTo(x0 + line / 2, base);
      ctx.lineTo(Math.max(x, x0 + line / 2), base);
      ctx.stroke();
      ctx.beginPath();
      ctx.arc(x, base, r, 0, Math.PI * 2);
      ctx.fillStyle = main;
      ctx.fill();
      ctx.lineWidth = 1.6;
      ctx.strokeStyle = "#fff";
      ctx.stroke();
    };

    const draw = () => {
      const dpr = devicePixelRatio || 1;
      const w = cv.clientWidth;
      const h = cv.clientHeight;
      if (!w || !h) return;
      if (cv.width !== Math.round(w * dpr) || cv.height !== Math.round(h * dpr)) {
        cv.width = Math.round(w * dpr);
        cv.height = Math.round(h * dpr);
      }
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, w, h);
      const base = h - 5; // la línea, a la altura de la barra de Apple
      const r = 4.5; // radio del círculo
      const x0 = 1;
      const x = r + 2 + (w - 2 * r - 4) * progress();
      const main = accent();
      const pal = colors.length ? colors : [main, main, main, main, main];
      ctx.lineCap = "round";

      if (style === "v2") {
        // Como el widget: el primer color de la carátula manda.
        drawSwell(x0, x, base, pal);
        return;
      }

      // Lo que falta: línea fina y apagada.
      ctx.strokeStyle = "rgba(255,255,255,0.28)";
      ctx.lineWidth = 2;
      ctx.beginPath();
      ctx.moveTo(x + r, base);
      ctx.lineTo(w - 1, base);
      ctx.stroke();

      // Las olas: anchas, bajas y translúcidas, superpuestas, la más alta
      // detrás, desde el principio de la barra; cada una se aclara hacia arriba.
      const span = x - x0;
      if (amp > 0.01 && span > 12) {
        layers.forEach((l, i) => {
          const hh = amp * l.h * (0.6 + 0.4 * Math.sin(l.b)) * MAX_H;
          ctx.beginPath();
          ctx.moveTo(x0, base);
          for (let px = x0; ; px = Math.min(x, px + 1)) {
            const u = (px - x0) / 120; // mismo tamaño de onda en toda la canción
            const env = smooth(x0, x0 + 6, px) * (1 - smooth(x - 7, x, px));
            ctx.lineTo(px, base - hh * at(l, u) * env);
            if (px >= x) break;
          }
          ctx.closePath();
          const g = ctx.createLinearGradient(0, base - hh, 0, base);
          const c = pal[i % pal.length];
          g.addColorStop(0, c);
          g.addColorStop(1, c);
          ctx.fillStyle = g;
          // Más transparente arriba: se superpone una capa suave encima.
          ctx.globalAlpha = 0.7;
          ctx.fill();
          ctx.save();
          ctx.clip();
          const fade = ctx.createLinearGradient(0, base - hh, 0, base);
          fade.addColorStop(0, "rgba(0,0,0,0)");
          fade.addColorStop(1, c);
          ctx.globalAlpha = 0.3;
          ctx.fillStyle = fade;
          ctx.fillRect(x0, base - hh - 1, span + 1, hh + 2);
          ctx.restore();
        });
        ctx.globalAlpha = 1;
      }

      // La base: gruesa desde el principio, del color principal.
      ctx.fillStyle = pal[0];
      ctx.beginPath();
      ctx.moveTo(x0, base - 1.4);
      ctx.lineTo(x, base - 2.2);
      ctx.lineTo(x, base + 2.2);
      ctx.lineTo(x0, base + 1.4);
      ctx.closePath();
      ctx.fill();

      // El punto: del color principal con un anillo claro, sin halo.
      ctx.beginPath();
      ctx.arc(x, base, 4.5, 0, Math.PI * 2);
      ctx.fillStyle = pal[0];
      ctx.fill();
      ctx.lineWidth = 1.6;
      ctx.strokeStyle = "rgba(255,255,255,0.95)";
      ctx.stroke();
    };

    const frame = () => {
      raf = 0;
      timer = 0;
      if (!dynamic || document.hidden) {
        lastT = 0;
        return;
      }
      if (!attach()) {
        timer = setTimeout(frame, 1000); // la barra aún no existe
        return;
      }
      const now = performance.now();
      const dt = lastT ? Math.min(0.1, (now - lastT) / 1000) : 0;
      lastT = now;
      const idle = document.documentElement.classList.contains("rg-idle");
      amp += ((playing ? 1 : 0) - amp) * Math.min(1, dt * 3);
      if (!idle && playing) {
        swellT += dt;
        for (const l of layers) {
          l.p[0] += l.v[0] * dt;
          l.p[1] += l.v[1] * dt;
          l.b += l.bv * dt;
        }
      }
      draw();
      const moving = playing || amp > 0.01 || now < busyUntil;
      if (!moving) {
        lastT = 0;
        return;
      }
      // Sin foco: las olas quietas, solo el progreso, dos veces por segundo.
      if (idle) timer = setTimeout(frame, 500);
      else raf = requestAnimationFrame(frame);
    };

    return {
      kick() {
        busyUntil = performance.now() + 900;
        if (raf || timer) return;
        raf = requestAnimationFrame(frame);
      },
      song(title) {
        // Solo al cambiar de canción: si no, las olas saltarían.
        if (title === lastSong) return;
        lastSong = title;
        let h = 7;
        for (const c of title) h = (h * 31 + c.charCodeAt(0)) % 100000;
        rnd = h + 1;
        reseed();
      },
      // Colores de la carátula para las olas (el último, para la cuña).
      colors(list) {
        colors = list;
      },
    };
  })();
  document.addEventListener("visibilitychange", () => wave.kick());
  addEventListener("focus", () => wave.kick());
  document.addEventListener("seeked", () => wave.kick(), true);

  // Apple Music usa varios elementos de audio (la canción y la siguiente
  // precargada): suena si CUALQUIERA de ellos suena, no el último que avisó.
  const media = new Set();
  const onMedia = (e) => {
    const el = e.target;
    if (!(el instanceof HTMLMediaElement)) return;
    media.add(el);
    let any = false;
    for (const x of media) {
      if (!x.isConnected && x.paused) media.delete(x);
      // Los vídeos mudos son carátulas animadas, no la música.
      else if (!x.muted && !x.paused && !x.ended) any = true;
    }
    playing = any;
    report();
  };
  for (const ev of ["playing", "pause", "ended", "emptied", "seeked"]) {
    document.addEventListener(ev, onMedia, true);
  }
  try {
    const d = Object.getOwnPropertyDescriptor(MediaSession.prototype, "metadata");
    Object.defineProperty(MediaSession.prototype, "metadata", {
      configurable: true,
      enumerable: d.enumerable,
      get: d.get,
      set(v) {
        d.set.call(this, v);
        setTimeout(report, 0);
      },
    });
  } catch (_) {}
  addEventListener("pagehide", () => send({ playing: false, title: "", artist: "", art: "" }));
})();
