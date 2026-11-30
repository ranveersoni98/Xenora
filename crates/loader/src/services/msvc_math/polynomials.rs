// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded polynomial recurrences for the MSVCP140_2 special-math exports.
//!
//! DLMF §18.9 gives the Hermite and Laguerre recurrences. DLMF §14.10
//! gives the Legendre degree recurrence. The associated Legendre diagonal
//! uses the phase-free Microsoft convention.

#[derive(Clone, Copy)]
pub(super) enum Family {
    Hermite,
    Laguerre,
    AssocLaguerre,
    Legendre,
    AssocLegendre,
}

impl Family {
    /// Accept finite inputs with degree and order at most 64. Hermite accepts
    /// [-32, 32], Laguerre [0, 32], and Legendre [-1, 1]. The caller handles
    /// NaN propagation and the result for unsupported inputs.
    pub(super) fn evaluate(self, n: u32, m: u32, x: f64) -> Option<f64> {
        const MAX_ORDER: u32 = 64;

        if n > MAX_ORDER || m > MAX_ORDER {
            return None;
        }
        match self {
            Self::Hermite if (-32.0..=32.0).contains(&x) => Some(hermite(n, x)),
            Self::Laguerre | Self::AssocLaguerre if (0.0..=32.0).contains(&x) => {
                let order = if matches!(self, Self::Laguerre) { 0 } else { m };
                Some(laguerre(n, order, x))
            }
            Self::Legendre | Self::AssocLegendre if (-1.0..=1.0).contains(&x) => {
                let order = if matches!(self, Self::Legendre) { 0 } else { m };
                Some(legendre(n, order, x))
            }
            _ => None,
        }
    }
}

fn hermite(n: u32, x: f64) -> f64 {
    let mut previous = 1.0;
    let mut current = 2.0 * x;
    for k in 1..n {
        let next = 2.0 * x * current - 2.0 * f64::from(k) * previous;
        (previous, current) = (current, next);
    }
    if n == 0 { previous } else { current }
}

fn laguerre(n: u32, m: u32, x: f64) -> f64 {
    let order = f64::from(m);
    let mut previous = 1.0;
    let mut current = 1.0 + order - x;
    for k in 1..n {
        let k = f64::from(k);
        let next = ((2.0 * k + order + 1.0 - x) * current - (k + order) * previous) / (k + 1.0);
        (previous, current) = (current, next);
    }
    if n == 0 { previous } else { current }
}

fn legendre(n: u32, m: u32, x: f64) -> f64 {
    if m > n {
        // The Microsoft wrapper negates the zero result for odd orders when
        // it removes the Condon–Shortley phase.
        return if m.is_multiple_of(2) { 0.0 } else { -0.0 };
    }

    // P_m^m = (2m - 1)!! (1 - x²)^(m/2), without the (-1)^m phase.
    // The factored radicand avoids cancellation for x close to either end.
    let root = ((1.0 - x) * (1.0 + x)).sqrt();
    let mut previous = 1.0;
    for i in 1..=m {
        previous *= f64::from(2 * i - 1) * root;
    }
    if n == m {
        return previous;
    }

    let mut current = f64::from(2 * m + 1) * x * previous;
    for k in m + 1..n {
        let next = (f64::from(2 * k + 1) * x * current - f64::from(k + m) * previous)
            / f64::from(k + 1 - m);
        (previous, current) = (current, next);
    }
    current
}
