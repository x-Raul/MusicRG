// Puente de medios genérico de MusicRG. Se ejecuta antes que la página en
// cualquier web del reproductor (Apple Music, YouTube Music, Spotify, una
// propia). Da `window.__rg` para el widget, la bandeja y el mezclador:
//   cmd("toggle" | "next" | "prev") y seek(segundos).
// Llama a lo que la propia página registró en la Media Session (`nexttrack`,
// `seekto`...) o, si no hay, al <video>/<audio> que suena. No usa la IPC de
// la app: Rust solo hace `eval` de estas llamadas. En Apple Music, `shell.js`
// se monta encima (MusicKit) y usa esto de respaldo.
(() => {
  if (window.top !== window || window.__rg) return;

  const debug = (...a) => {
    try {
      console.debug("[musicrg] bridge:", ...a);
    } catch (_) {}
  };

  // Handlers que la página registra en la Media Session.
  const handlers = Object.create(null);
  const session = navigator.mediaSession;
  if (session && typeof session.setActionHandler === "function") {
    const original = session.setActionHandler.bind(session);
    try {
      Object.defineProperty(session, "setActionHandler", {
        configurable: true,
        writable: true,
        value(action, handler) {
          // Primero el original: si la acción no existe, lanza igual que siempre.
          const r = original(action, handler);
          if (typeof handler === "function") handlers[action] = handler;
          else delete handlers[action];
          return r;
        },
      });
    } catch (e) {
      debug("cannot wrap setActionHandler", e);
    }
  }

  // El último <video>/<audio> al que la página dio play, aunque no esté en
  // el DOM (`new Audio()`).
  let last = null;
  try {
    const play = HTMLMediaElement.prototype.play;
    HTMLMediaElement.prototype.play = function (...args) {
      last = this;
      return play.apply(this, args);
    };
  } catch (_) {}

  // El que suena (o, si nada suena, el último que sonó o el que tenga algo cargado).
  const media = () => {
    const all = Array.from(document.querySelectorAll("video, audio"));
    if (last && !all.includes(last)) all.unshift(last);
    return (
      all.find((m) => !m.paused && !m.muted) ||
      all.find((m) => !m.paused) ||
      (last && last.currentSrc ? last : null) ||
      all.find((m) => m.currentSrc && m.readyState > 0) ||
      null
    );
  };

  // Llama al handler de la página para `action`; `false` si no hay.
  const call = (action, details) => {
    const h = handlers[action];
    if (!h) return false;
    try {
      h({ action, ...details });
    } catch (e) {
      debug(action, "failed", e);
    }
    return true;
  };

  window.__rg = {
    hasBridge: true,
    cmd(name) {
      if (name === "toggle") {
        const m = media();
        const playing = m ? !m.paused : !!session && session.playbackState === "playing";
        if (call(playing ? "pause" : "play")) return;
        if (!m) return debug("toggle: nothing to play");
        if (playing) m.pause();
        else Promise.resolve(m.play()).catch(() => {});
        return;
      }
      if (name === "next") {
        if (!call("nexttrack")) debug("next: the page has no nexttrack");
        return;
      }
      if (name === "prev") {
        if (!call("previoustrack")) debug("prev: the page has no previoustrack");
      }
    },
    seek(secs) {
      if (typeof secs !== "number" || !Number.isFinite(secs) || secs < 0) return;
      if (call("seekto", { seekTime: secs, fastSeek: false })) return;
      const m = media();
      if (m) m.currentTime = secs;
      else debug("seek: nothing playing");
    },
  };
})();
