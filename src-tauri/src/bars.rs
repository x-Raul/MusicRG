//! Barritas de sonido que forman el deslizador de cada fila del mezclador,
//! como las del widget "Classic": finas, redondeadas y centradas en vertical.
//! En silencio se quedan en puntitos.
//!
//! Es sonido de verdad: cada fila captura el audio de su app (o de la salida
//! entera, la del dispositivo) y enseña su espectro, de graves a agudos. Solo
//! se captura mientras la fila suena con el mezclador abierto.

use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;

use crate::audio::{Capture, Source, BANDS};

/// Cuántas barras: las que llenan el deslizador de volumen.
pub const COUNT: usize = 41;
/// Ancho de cada barra y hueco entre ellas (DIP).
pub const BAR_W: f32 = 3.0;
pub const BAR_GAP: f32 = 2.0;
/// Ancho de todas juntas.
pub const WIDTH: f32 = COUNT as f32 * (BAR_W + BAR_GAP) - BAR_GAP;
/// Alto con todo el volumen; en silencio, un puntito (tan alto como ancho).
pub const MAX_H: f32 = 24.0;

/// Opacidad de una barra de `h` DIP de alto: brilla más cuanto más sube.
/// La misma en el widget y en el mezclador.
pub fn alpha(h: f32) -> f32 {
    0.72 + 0.28 * loudness(h)
}

/// Lo fuerte que suena una barra de `h` DIP: 0 = puntito, 1 = a tope.
fn loudness(h: f32) -> f32 {
    ((h - BAR_W) / (MAX_H - BAR_W)).clamp(0.0, 1.0)
}

/// Tono de una barra de `h` DIP: el mismo color, más oscuro cuando suena
/// flojo y más claro cuando suena fuerte. No toca la opacidad.
pub fn tone(c: D2D1_COLOR_F, h: f32) -> D2D1_COLOR_F {
    let k = loudness(h);
    let f = |v: f32| {
        let low = v * 0.84;
        let high = v + (1.0 - v) * 0.38;
        low + (high - low) * k
    };
    D2D1_COLOR_F { r: f(c.r), g: f(c.g), b: f(c.b), a: c.a }
}

/// Por debajo de este nivel (0-1, en decibelios) cuenta como silencio.
const SILENCE: f32 = 0.03;
/// Lo que tardan en subir y en bajar (s).
const T_UP: f32 = 0.025;
const T_DOWN: f32 = 0.09;
/// Callada este tiempo, la fila deja de capturar.
const REST: Duration = Duration::from_secs(3);
/// Si no se pudo capturar, cuándo se vuelve a probar.
const RETRY: Duration = Duration::from_secs(5);

/// La captura de una fila. Al soltarla, su hilo termina solo.
struct Tap {
    source: Source,
    capture: Capture,
    since: Instant,
}

impl Tap {
    fn new(source: Source) -> Self {
        let capture = Capture::default();
        capture.start(source);
        Self { source, capture, since: Instant::now() }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.capture.stop();
    }
}

/// Las barras de una fila.
#[derive(Default)]
pub struct Bars {
    tap: Option<Tap>,
    /// La última vez que sonó.
    heard: Option<Instant>,
    wave: Wave,
}

impl Bars {
    /// El proceso que se está oyendo, si es el de una app.
    pub fn pid(&self) -> Option<u32> {
        match self.tap.as_ref()?.source {
            Source::App(pid) => Some(pid),
            _ => None,
        }
    }

    /// Avanza `dt` segundos. `level`: el medidor de la fila (0-1; 0 si está
    /// silenciada); `from`: de quién oír el sonido. Devuelve si algo se movió
    /// (hay que repintar).
    pub fn step(&mut self, dt: f32, level: f32, from: Option<Source>) -> bool {
        let now = Instant::now();
        if level <= SILENCE {
            if self.heard.is_none_or(|t| now - t > REST) {
                self.tap = None;
            }
            return self.wave.step(dt, &[0.0; BANDS]);
        }
        self.heard = Some(now);
        let stale = self.tap.as_ref().is_none_or(|t| {
            from.is_some_and(|f| f != t.source) || (t.capture.failed() && now - t.since > RETRY)
        });
        if stale {
            self.tap = from.map(Tap::new);
        }
        let bands = match &self.tap {
            Some(t) if !t.capture.failed() => std::array::from_fn(|i| t.capture.levels().get(i)),
            // Windows no deja oírla: al menos su nivel, igual en todas.
            _ => [level * 0.6; BANDS],
        };
        self.wave.step(dt, &bands)
    }

    /// El espectro que se está pintando.
    pub fn bands(&self) -> &[f32; BANDS] {
        &self.wave.v
    }

    /// El alto (DIP) de las `COUNT` barras: el espectro repartido en las
    /// `lit` primeras y puntitos en el resto.
    pub fn heights(&self, lit: usize) -> Vec<f32> {
        self.wave.heights(lit)
    }
}

/// Arriba y abajo de una barra de `h` DIP en una fila centrada en `cy`:
/// centrada o, con `flat`, apoyada en la base de la barra más alta.
pub fn span(cy: f32, h: f32, flat: bool) -> (f32, f32) {
    if flat {
        (cy + MAX_H / 2.0 - h, cy + MAX_H / 2.0)
    } else {
        (cy - h / 2.0, cy + h / 2.0)
    }
}

/// Centro del pomo de radio `r` de esa fila: con `flat`, apoyado en la base.
pub fn knob_y(cy: f32, r: f32, flat: bool) -> f32 {
    if flat {
        cy + MAX_H / 2.0 - r
    } else {
        cy
    }
}

/// Dónde empieza la barra `i` (DIP).
pub fn x(i: usize) -> f32 {
    i as f32 * (BAR_W + BAR_GAP)
}

/// Iguala el espectro: con el volumen bajo, las barras y las olas también se
/// mueven. Lo usan igual el mezclador y el widget.
#[derive(Default)]
pub struct Gain {
    /// Lo más alto de los últimos segundos.
    top: f32,
}

impl Gain {
    pub fn apply(&mut self, dt: f32, bands: &[f32; BANDS]) -> [f32; BANDS] {
        let loud = bands.iter().copied().fold(0.0, f32::max);
        self.top = if loud > self.top { loud } else { self.top + (loud - self.top) * (1.0 - (-dt / 6.0).exp()) };
        let gain = (0.95 / self.top.max(0.01)).min(2.5);
        // Un poco de contraste: los golpes destacan sobre el fondo.
        bands.map(|b| (b * gain).clamp(0.0, 1.0).powf(1.4))
    }
}

/// El espectro suavizado que se pinta.
#[derive(Default)]
struct Wave {
    v: [f32; BANDS],
    gain: Gain,
}

impl Wave {
    fn step(&mut self, dt: f32, bands: &[f32; BANDS]) -> bool {
        let mut moved = false;
        for (v, goal) in self.v.iter_mut().zip(self.gain.apply(dt, bands)) {
            let tau = if goal > *v { T_UP } else { T_DOWN };
            let mut next = *v + (goal - *v) * (1.0 - (-dt / tau).exp());
            // Llega al puntito del todo: callada no gasta fotogramas.
            if goal <= 0.0 && next < 0.01 {
                next = 0.0;
            }
            moved |= (next - *v).abs() > 0.001 || (next <= 0.0 && *v > 0.0);
            *v = next;
        }
        moved
    }

    fn heights(&self, lit: usize) -> Vec<f32> {
        let mut h: Vec<f32> = spread(&self.v, lit).into_iter().map(|v| BAR_W + (MAX_H - BAR_W) * v).collect();
        h.resize(COUNT, BAR_W);
        h
    }
}

/// Reparte `bands` (el espectro) en `n` barras, de la primera a la última
/// banda, pasando suave de una a otra.
pub fn spread(bands: &[f32], n: usize) -> Vec<f32> {
    let last = bands.len().saturating_sub(1);
    (0..n)
        .map(|i| {
            let at = i as f32 * last as f32 / n.saturating_sub(1).max(1) as f32;
            let k = (at as usize).min(last);
            let (a, b) = (bands[k], bands[(k + 1).min(last)]);
            a + (b - a) * (at - k as f32)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: f32 = 1.0 / 60.0;

    /// Cuanto más fuerte, más claro, sin saltos ni salirse de rango.
    #[test]
    fn tone_gets_lighter_with_loudness() {
        let c = D2D1_COLOR_F { r: 1.0, g: 0.3, b: 0.43, a: 0.5 };
        let mut last = 0.0;
        for i in 0..=20 {
            let t = tone(c, BAR_W + (MAX_H - BAR_W) * i as f32 / 20.0);
            let sum = t.r + t.g + t.b;
            assert!(sum > last && [t.r, t.g, t.b].iter().all(|v| (0.0..=1.0).contains(v)));
            assert!((t.a - 0.5).abs() < f32::EPSILON);
            last = sum;
        }
    }

    /// Planas, todas (y el pomo) acaban en la misma base, la de la más alta.
    #[test]
    fn flat_bars_and_the_knob_share_one_baseline() {
        let base = 50.0 + MAX_H / 2.0;
        for h in [BAR_W, 10.0, MAX_H] {
            let (t, b) = span(50.0, h, true);
            assert!((b - base).abs() < 1e-4 && (b - t - h).abs() < 1e-4);
            let (t, b) = span(50.0, h, false);
            assert!((f32::midpoint(t, b) - 50.0).abs() < 1e-4 && (b - t - h).abs() < 1e-4);
        }
        assert!((knob_y(50.0, 6.0, true) + 6.0 - base).abs() < 1e-4);
        assert!((knob_y(50.0, 6.0, false) - 50.0).abs() < 1e-4);
    }

    fn all_dots(w: &Wave) -> bool {
        w.heights(COUNT).iter().all(|h| (h - BAR_W).abs() < f32::EPSILON)
    }

    fn after(bands: &[f32; BANDS], steps: usize) -> Wave {
        let mut w = Wave::default();
        for _ in 0..steps {
            w.step(DT, bands);
        }
        w
    }

    #[test]
    fn taller_bars_shine_more() {
        assert!((alpha(BAR_W) - 0.72).abs() < 1e-5 && (alpha(MAX_H) - 1.0).abs() < 1e-5);
        assert!(alpha(10.0) < alpha(18.0));
    }

    #[test]
    fn silence_is_a_row_of_still_dots() {
        let mut b = Bars::default();
        // Callada no se repinta ni captura nada.
        assert!(!b.step(DT, 0.0, Some(Source::Output)) && b.tap.is_none());
        assert!(all_dots(&b.wave));
        // Al callar tras sonar vuelve a los puntitos, y se para.
        let mut w = after(&[0.8; BANDS], 60);
        assert!(!all_dots(&w));
        for _ in 0..90 {
            w.step(DT, &[0.0; BANDS]);
        }
        assert!(all_dots(&w) && !w.step(DT, &[0.0; BANDS]));
    }

    #[test]
    fn bars_draw_the_sound_itself() {
        // Solo graves: suben las de la izquierda. Solo agudos, las de la derecha.
        let bass = after(&std::array::from_fn(|i| if i < 3 { 0.8 } else { 0.0 }), 60).heights(COUNT);
        let treble = after(&std::array::from_fn(|i| if i > 10 { 0.8 } else { 0.0 }), 60).heights(COUNT);
        assert!(bass[0] > 12.0 && (bass[COUNT - 1] - BAR_W).abs() < 0.01);
        assert!(treble[COUNT - 1] > 12.0 && (treble[0] - BAR_W).abs() < 0.01);
        // Un sonido que no cambia no se mueve: no hay vaivén inventado.
        let mut w = after(&[0.5; BANDS], 120);
        assert!(!w.step(DT, &[0.5; BANDS]));
    }

    #[test]
    fn each_row_follows_only_its_own_sound() {
        let run = |other: f32| {
            let mut rows: [Wave; 3] = std::array::from_fn(|_| Wave::default());
            for _ in 0..60 {
                for (w, level) in rows.iter_mut().zip([0.6, other, 0.0]) {
                    w.step(DT, &[level; BANDS]);
                }
            }
            rows
        };
        let (quiet, loud) = (run(0.0), run(1.0));
        assert_eq!(quiet[0].heights(COUNT), loud[0].heights(COUNT));
        assert!(all_dots(&quiet[1]) && !all_dots(&loud[1]));
        assert!(all_dots(&quiet[2]) && all_dots(&loud[2]));
    }

    #[test]
    fn the_whole_spectrum_fits_in_the_lit_part() {
        let w = after(&std::array::from_fn(|i| if i > 10 { 0.8 } else { 0.0 }), 60);
        for lit in [0, 1, 6, 20, COUNT] {
            let h = w.heights(lit);
            assert_eq!(h.len(), COUNT);
            assert!(h.iter().all(|h| (BAR_W..=MAX_H).contains(h)));
            assert!(h[lit..].iter().all(|h| (h - BAR_W).abs() < f32::EPSILON));
            assert!(lit < 2 || h[lit - 1] > 12.0);
        }
    }

    #[test]
    fn spreading_keeps_the_ends_and_the_silence() {
        let bands: Vec<f32> = (0..14).map(|i| i as f32 / 13.0).collect();
        for n in [2, 14, 24, 41] {
            let v = spread(&bands, n);
            assert_eq!(v.len(), n);
            assert!(v[0].abs() < 1e-5 && (v[n - 1] - 1.0).abs() < 1e-5);
            assert!(v.windows(2).all(|w| w[1] > w[0]));
        }
        assert!(spread(&[0.0; 14], 30).iter().all(|v| v.abs() < f32::EPSILON));
    }
}
