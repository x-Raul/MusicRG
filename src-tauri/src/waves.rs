//! Olas del estilo "Dynamic": cinco, chicas y translúcidas, cada una de un
//! color de la carátula y movida por su grupo de bandas del audio (de graves
//! a agudos). Las usan igual el widget y la línea de tiempo del mezclador.

use crate::audio::BANDS;

pub const COUNT: usize = 5;
/// Alto relativo de cada ola, de detrás adelante.
const HEIGHT: [f32; COUNT] = [1.0, 0.86, 0.74, 0.62, 0.5];
const GROUPS: [(usize, usize); COUNT] = [(0, 3), (3, 6), (6, 8), (8, 11), (11, BANDS)];

/// Una ola: dos senos lentos a lo largo de lo escuchado (`f`, frecuencia
/// en ciclos; `p`, fase; `v`, cuánto corre la fase por segundo). Así cambia
/// de forma sin saltos, como en One UI. `level` es el audio de su grupo de
/// bandas, muy suavizado.
#[derive(Clone, Copy, Default)]
struct Wave {
    f: [f32; 2],
    p: [f32; 2],
    v: [f32; 2],
    level: f32,
}

pub struct Waves {
    w: [Wave; COUNT],
}

impl Default for Waves {
    fn default() -> Self {
        let mut w = Self { w: [Wave::default(); COUNT] };
        w.song("");
        w
    }
}

impl Waves {
    /// Cada canción, sus olas: formas y velocidades sacadas del título (las
    /// mismas en el widget y en el mezclador).
    pub fn song(&mut self, title: &str) {
        use std::f32::consts::TAU;
        let mut rng = title.bytes().fold(0x2545_f491u32, |h, c| h.rotate_left(5) ^ u32::from(c)).max(1);
        // xorshift: basta para mover las olas.
        let mut r = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            (rng >> 8) as f32 / (1u32 << 24) as f32
        };
        for w in &mut self.w {
            w.f = [1.2 + 1.2 * r(), 2.8 + 1.8 * r()];
            w.p = [TAU * r(), TAU * r()];
            // Siempre hacia el punto (la fase resta en `height`).
            w.v = [1.6 + 1.6 * r(), 1.0 + 1.2 * r()];
        }
    }

    /// Las fases corren despacio y el alto sigue, suavizado, al audio de su
    /// grupo de bandas. Nada salta; en pausa no corren.
    pub fn step(&mut self, dt: f32, bands: &[f32; BANDS], playing: bool) {
        let k = 1.0 - (-dt / 0.1).exp();
        for (w, (a, b)) in self.w.iter_mut().zip(GROUPS) {
            let band = bands[a..b].iter().copied().fold(0.0, f32::max);
            let target = if playing { (0.3 + band).min(1.0) } else { 0.0 };
            w.level += (target - w.level) * k;
            if playing {
                // Con más música, corren un poco más.
                let speed = 0.6 + 1.2 * w.level;
                w.p[0] += w.v[0] * dt * speed;
                w.p[1] += w.v[1] * dt * speed;
            }
        }
    }

    /// Lo más alto (0-1) que llega ahora la ola `i`.
    pub fn crest(&self, i: usize) -> f32 {
        HEIGHT[i] * (0.2 + 0.8 * self.w[i].level)
    }

    /// Alto (0-1) de la ola `i` a `x` DIP del principio, con `span` DIP
    /// escuchados.
    pub fn height(&self, i: usize, x: f32, span: f32) -> f32 {
        use std::f32::consts::TAU;
        let w = &self.w[i];
        // En unidades de 120 DIP: las ondas miden lo mismo al principio de la
        // canción que al final.
        let u = x / 120.0;
        let a = 0.5 + 0.5 * (TAU * w.f[0] * u - w.p[0]).sin();
        let b = 0.65 + 0.35 * (TAU * w.f[1] * u - w.p[1]).sin();
        self.crest(i) * a * b * env(x / span.max(1.0))
    }
}

/// Envolvente a lo largo de lo escuchado (`u`, 0-1): sale de la línea, sube
/// cada vez más despacio hasta la cima, hacia el 75 %, y de ahí cae deprisa
/// (sin rebotes) hasta cero en el punto, que se la traga.
fn env(u: f32) -> f32 {
    let smooth = |k: f32| {
        let k = k.clamp(0.0, 1.0);
        k * k * (3.0 - 2.0 * k)
    };
    let rise = 1.0 - (1.0 - (u / 0.75).clamp(0.0, 1.0)).powf(2.5);
    rise * (1.0 - smooth((u - 0.75) / 0.25))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_is_a_mountain_that_dies_at_the_dot() {
        assert!(env(0.0).abs() < 1e-6 && env(1.0).abs() < 1e-6);
        let e: Vec<f32> = (0..=100).map(|i| env(i as f32 / 100.0)).collect();
        assert!(e[..=75].windows(2).all(|w| w[1] >= w[0]));
        assert!(e[75..].windows(2).all(|w| w[1] <= w[0]));
        assert!(e[5] > 0.1 && e[10] < 0.4);
    }

    #[test]
    fn same_song_and_sound_give_the_same_waves() {
        // Lo que garantiza el mismo dibujo en el widget y en el mezclador.
        let bands = std::array::from_fn(|i| i as f32 / 14.0);
        let run = |title: &str| {
            let mut w = Waves::default();
            w.song(title);
            for _ in 0..90 {
                w.step(1.0 / 60.0, &bands, true);
            }
            (0..COUNT).map(|i| w.height(i, 60.0, 150.0)).collect::<Vec<_>>()
        };
        assert_eq!(run("Song"), run("Song"));
        assert_ne!(run("Song"), run("Other"));
    }

    #[test]
    fn heights_are_bounded_and_stop_in_pause() {
        let mut w = Waves::default();
        for _ in 0..300 {
            w.step(1.0 / 60.0, &[1.0; BANDS], true);
            for i in 0..COUNT {
                assert!((0.0..=1.0).contains(&w.height(i, 40.0, 150.0)));
            }
        }
        let p = w.w[0].p;
        w.step(0.1, &[1.0; BANDS], false);
        assert_eq!(p, w.w[0].p);
    }
}
