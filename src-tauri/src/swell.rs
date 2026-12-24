//! Olas del estilo "Pro": las del reproductor de One UI 9, sacadas de
//! vídeos del teléfono fotograma a fotograma.
//!
//! Cinco capas de crestas redondas, rellenas y sin contorno. Detrás, altas y
//! del color de la canción o grises; delante, blancas, casi opacas, más bajas
//! y más lentas: de ahí la profundidad. Todas corren hacia el punto, salen de
//! la línea en rampa y se apagan al llegar a él.

/// Una capa de crestas, todas iguales y a la par.
pub struct Layer {
    /// Del color de la canción (0) al blanco (1).
    pub white: f32,
    pub alpha: f32,
    /// Alto de sus crestas (0-1).
    height: f32,
    /// Alto entre crestas (0-1 de `height`): las de delante no bajan a cero.
    floor: f32,
    /// De cresta a cresta, en fracción de lo escuchado.
    gap: f32,
    /// Lo que avanza por segundo, en fracción de lo escuchado.
    speed: f32,
    /// Dónde empieza (en crestas).
    start: f64,
}

/// De atrás adelante.
pub const LAYERS: [Layer; 5] = [
    Layer { white: 1.0, alpha: 0.30, height: 0.95, floor: 0.0, gap: 0.58, speed: 0.33, start: 0.0 },
    Layer { white: 0.0, alpha: 0.88, height: 1.0, floor: 0.0, gap: 0.62, speed: 0.33, start: 0.55 },
    Layer { white: 0.75, alpha: 0.38, height: 0.72, floor: 0.0, gap: 0.47, speed: 0.29, start: 0.35 },
    Layer { white: 1.0, alpha: 0.35, height: 0.62, floor: 0.0, gap: 0.40, speed: 0.26, start: 0.8 },
    Layer { white: 0.94, alpha: 0.95, height: 0.56, floor: 0.22, gap: 0.29, speed: 0.20, start: 0.1 },
];

/// Separación mínima entre crestas (DIP): con poco escuchado, ninguna aguja.
const MIN_GAP: f32 = 26.0;
/// Alto máximo respecto a lo escuchado: al empezar la canción son bajitas.
const SLOPE: f32 = 0.16;

#[derive(Clone, Default)]
pub struct Swell {
    /// Segundos corriendo (en `f64`: el widget puede estar horas).
    t: f64,
    /// Audio suavizado (0-1).
    level: f32,
}

impl Swell {
    /// Avanza `dt` segundos con el audio `level` (0-1). En pausa no corre.
    pub fn step(&mut self, dt: f32, level: f32, running: bool) {
        let tau = if level > self.level { 0.12 } else { 0.55 };
        self.level += (level.clamp(0.0, 1.0) - self.level) * (1.0 - (-dt / tau).exp());
        if running {
            self.t += f64::from(dt);
        }
    }

    /// Alto de la capa `l` en `u` (0-1 de lo escuchado), en las unidades de
    /// `max_h`. `span`: lo escuchado, en DIP.
    pub fn height(&self, l: &Layer, u: f32, span: f32, max_h: f32) -> f32 {
        use std::f32::consts::TAU;
        let gap = l.gap.max(MIN_GAP / span.max(1.0));
        // En crestas; se envuelve cada 5, donde también cierra `vary`.
        let run = (l.start + self.t * f64::from(l.speed / l.gap)).rem_euclid(5.0) as f32;
        let x = u / gap - run;
        let crest = (0.5 + 0.5 * (TAU * x).cos()).powf(1.35);
        // Unas crestas más altas que otras, pero cada una siempre igual.
        let vary = 0.86 + 0.14 * (TAU * x * 0.4 + l.gap * 20.0).sin();
        let body = l.floor + (1.0 - l.floor) * crest * vary;
        max_h.min(span * SLOPE) * l.height * body * (0.35 + 0.65 * self.level) * env(u)
    }
}

/// Rampa desde el principio, la cima algo antes de la mitad y bajada larga
/// hasta cero en el punto.
fn env(u: f32) -> f32 {
    (std::f32::consts::PI * u.clamp(0.0, 1.0).powf(0.9)).sin().max(0.0).powf(1.15)
}

#[cfg(test)]
mod tests {
    use super::{env, Swell, LAYERS};

    #[test]
    fn starts_low_from_the_line_and_dies_at_the_dot() {
        assert!(env(0.0) < 1e-5 && env(1.0) < 1e-3);
        assert!(env(0.05) > 0.1 && env(0.1) < 0.45, "se ve pronto, pero baja");
        let top = (0..=100).max_by(|&a, &b| env(a as f32 / 100.0).total_cmp(&env(b as f32 / 100.0)));
        assert!((40..=52).contains(&top.unwrap_or(0)));
    }

    #[test]
    fn never_taller_than_allowed_and_small_when_short() {
        let mut s = Swell::default();
        for _ in 0..600 {
            s.step(1.0 / 60.0, 1.0, true);
            for l in &LAYERS {
                for i in 0..=50 {
                    let u = i as f32 / 50.0;
                    assert!((0.0..=20.0).contains(&s.height(l, u, 200.0, 20.0)));
                    assert!(s.height(l, u, 20.0, 20.0) <= 20.0 * 0.16 + 1e-3);
                }
            }
        }
    }

    /// Sin saltos entre fotogramas, tampoco cuando la fase da la vuelta.
    #[test]
    fn moves_without_jumps_for_a_long_time() {
        let mut s = Swell::default();
        s.step(1.0, 1.0, true);
        for l in &LAYERS {
            let mut s = s.clone();
            let mut last = s.height(l, 0.45, 200.0, 20.0);
            for _ in 0..6000 {
                s.step(1.0 / 60.0, 1.0, true);
                let h = s.height(l, 0.45, 200.0, 20.0);
                assert!((h - last).abs() < 1.5, "{last} -> {h}");
                last = h;
            }
        }
    }

    #[test]
    fn stops_in_pause() {
        let mut s = Swell::default();
        s.step(1.0, 1.0, true);
        let t = s.t;
        s.step(1.0, 0.0, false);
        assert!((s.t - t).abs() < 1e-9);
    }
}
