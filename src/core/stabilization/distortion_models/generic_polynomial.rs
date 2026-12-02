// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2026 Adrian <adrian.eddy at gmail>
//
// Generic polynomial fisheye projection — proto's `GenericPolynomial` variant.
// Maps theta (radians from optical axis) to a dimensionless normalized image radius:
//   r_normalized = k0*theta + k1*theta^2 + k2*theta^3 + ... + k11*theta^12
// k0 ~= 1.0 for paraxial. Output pixels = r_normalized * f_x_pixels;
// the per-axis pixel scaling happens in the main kernel via `params.f`.
// Calibrations shorter than 12 terms ride on zero-padded trailing slots.

use super::{Real, c};
use crate::stabilization::KernelParams;

// Clamp the angle just under tan()'s 90 deg asymptote and continue the radius linearly past it so over-FOV rays
// stay large and monotonic instead of folding back into the frame; r_limit then clips them (same as sony.rs).
const TMAX: f32 = 1.5533; // ~89 deg
const TT: f32 = 57.14902; // tan(TMAX)

#[derive(Default, Clone)]
pub struct GenericPolynomial {}

impl GenericPolynomial {
    /// `point`: normalized (recorded pixel - c) / f. Image -> ray direction in the normalized image plane (|.| = tan theta).
    pub fn undistort_point(&self, point: (f32, f32), params: &KernelParams) -> Option<(f32, f32)> {
        if params.k[..12].iter().all(|&v| v == 0.0) {
            return Some(point);
        }

        const EPS: f32 = 1e-6;

        let theta_d = (point.0 * point.0 + point.1 * point.1).sqrt();
        if theta_d <= EPS {
            return Some(point);
        }

        let mut converged = false;
        let mut theta = 0.0_f32;

        // Newton iteration on r_normalized(theta) - theta_d = 0
        for _ in 0..15 {
            let theta2 = theta * theta;
            let theta3 = theta2 * theta;
            let theta4 = theta2 * theta2;
            let theta5 = theta2 * theta3;
            let theta6 = theta3 * theta3;
            let theta7 = theta3 * theta4;
            let theta8 = theta4 * theta4;
            let theta9 = theta4 * theta5;
            let theta10 = theta5 * theta5;
            let theta11 = theta5 * theta6;

            let k0 = params.k[0];
            let k1_t1 = params.k[1] * theta;
            let k2_t2 = params.k[2] * theta2;
            let k3_t3 = params.k[3] * theta3;
            let k4_t4 = params.k[4] * theta4;
            let k5_t5 = params.k[5] * theta5;
            let k6_t6 = params.k[6] * theta6;
            let k7_t7 = params.k[7] * theta7;
            let k8_t8 = params.k[8] * theta8;
            let k9_t9 = params.k[9] * theta9;
            let k10_t10 = params.k[10] * theta10;
            let k11_t11 = params.k[11] * theta11;

            let f = theta
                * (k0
                    + k1_t1
                    + k2_t2
                    + k3_t3
                    + k4_t4
                    + k5_t5
                    + k6_t6
                    + k7_t7
                    + k8_t8
                    + k9_t9
                    + k10_t10
                    + k11_t11)
                - theta_d;
            let fp = k0
                + 2.0 * k1_t1
                + 3.0 * k2_t2
                + 4.0 * k3_t3
                + 5.0 * k4_t4
                + 6.0 * k5_t5
                + 7.0 * k6_t6
                + 8.0 * k7_t7
                + 9.0 * k8_t8
                + 10.0 * k9_t9
                + 11.0 * k10_t10
                + 12.0 * k11_t11;

            if fp.abs() < 1e-12 {
                break;
            }
            let theta_fix = (f / fp).clamp(-0.9, 0.9);
            theta -= theta_fix;
            if theta_fix.abs() < EPS {
                converged = true;
                break;
            }
        }

        if !converged || !(theta > 0.0 && theta < std::f32::consts::PI) {
            return None;
        }

        let rr = if theta < TMAX {
            theta.tan()
        } else {
            TT + (theta - TMAX) * (1.0 + TT * TT)
        };
        if params.r_limit > 0.0 && rr > params.r_limit {
            return None;
        }

        let scale = rr / theta_d;
        Some((point.0 * scale, point.1 * scale))
    }

    /// `(x, y, z)`: the ray direction; returns the normalized image coordinate (* f + c -> recorded pixel)
    pub fn distort_point(&self, x: f32, y: f32, z: f32, params: &KernelParams) -> (f32, f32) {
        if params.k[..12].iter().all(|&v| v == 0.0) {
            // No calibration: a pinhole, which has no image of a ray at or past 90 deg
            return if z > 1e-9 {
                (x / z, y / z)
            } else {
                (x * 1e9, y * 1e9)
            };
        }
        Self::distort(x, y, z, &params.k)
    }

    /// The projection itself, in either precision (see `Real`)
    pub fn distort<T: Real>(x: T, y: T, z: T, k: &[T]) -> (T, T) {
        let r = (x * x + y * y).sqrt();

        // atan2 against the ray's own z, so the angle stays valid past 90 deg
        let theta = r.atan2(z);

        let theta2 = theta * theta;
        let theta3 = theta2 * theta;
        let theta4 = theta2 * theta2;
        let theta5 = theta2 * theta3;
        let theta6 = theta3 * theta3;
        let theta7 = theta3 * theta4;
        let theta8 = theta4 * theta4;
        let theta9 = theta4 * theta5;
        let theta10 = theta5 * theta5;
        let theta11 = theta5 * theta6;
        let theta12 = theta6 * theta6;

        let theta_d = theta * k[0]
            + theta2 * k[1]
            + theta3 * k[2]
            + theta4 * k[3]
            + theta5 * k[4]
            + theta6 * k[5]
            + theta7 * k[6]
            + theta8 * k[7]
            + theta9 * k[8]
            + theta10 * k[9]
            + theta11 * k[10]
            + theta12 * k[11];

        let scale = if r < c(1e-12) { c(1.0) } else { theta_d / r };

        (x * scale, y * scale)
    }

    pub fn adjust_lens_profile(&self, _profile: &mut crate::LensProfile) {}

    pub fn distortion_derivative(&self, theta: f64, k: &[f64]) -> Option<f64> {
        if k.is_empty() {
            return None;
        }
        let n = k.len().min(12);
        let mut acc = 0.0_f64;
        let mut theta_pow = 1.0_f64;
        for i in 0..n {
            acc += (i as f64 + 1.0) * k[i] * theta_pow;
            theta_pow *= theta;
        }
        Some(acc)
    }

    pub fn id() -> &'static str {
        "generic_polynomial"
    }
    pub fn name() -> &'static str {
        "Generic polynomial"
    }

    pub fn opencl_functions(&self) -> &'static str {
        include_str!("generic_polynomial.cl")
    }
    pub fn wgsl_functions(&self) -> &'static str {
        include_str!("generic_polynomial.wgsl")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stabilization::distortion_models::DistortionModel;

    #[test]
    fn all_zero_coefficients_behave_as_pinhole_identity() {
        let m = GenericPolynomial::default();
        let params = KernelParams::default();
        assert_eq!(m.undistort_point((0.3, -0.4), &params), Some((0.3, -0.4)));
        let (dx, dy) = m.distort_point(0.3, -0.4, 2.0, &params);
        assert!((dx - 0.15).abs() < 1e-6 && (dy + 0.2).abs() < 1e-6);
    }

    #[test]
    fn distort_and_undistort_round_trip_rectilinear_and_wide() {
        let m = GenericPolynomial::default();
        let mut params = KernelParams::default();
        // Odd + even powers across all 12 terms (small monotone wide fisheye)
        params.k[..8].copy_from_slice(&[1.0, 0.02, -0.05, 0.004, 0.003, -0.0005, 0.0002, 0.0001]);

        for &(x, y, z) in &[(0.15_f32, -0.25_f32, 1.0_f32), (0.8, 0.4, 1.0), (1.4, -0.9, 1.0)] {
            let d = m.distort_point(x, y, z, &params);
            let u = m.undistort_point(d, &params).unwrap();
            assert!((u.0 - x / z).abs() < 1e-5, "u={u:?}, expected=({}, {})", x / z, y / z);
            assert!((u.1 - y / z).abs() < 1e-5, "u={u:?}, expected=({}, {})", x / z, y / z);
        }

        // Past-90-deg ray via linear continuation past TMAX
        let d_wide = m.distort_point(1.0, 0.0, -0.2, &params);
        let u_wide = m.undistort_point(d_wide, &params).unwrap();
        assert!(u_wide.0 > TT);
        params.r_limit = 5.0;
        assert!(m.undistort_point(d_wide, &params).is_none());
    }

    #[test]
    fn derivative_and_radial_distortion_limit_detect_fold() {
        let dm = DistortionModel::from_name("generic_polynomial");
        let k = [1.0, 0.0, -0.4]; // d/dtheta = 1 - 1.2 * theta^2 -> folds at theta = sqrt(1/1.2)
        let expected_theta = (1.0_f64 / 1.2).sqrt();
        let limit = dm.radial_distortion_limit(&k).unwrap();
        assert!((limit - expected_theta.tan()).abs() < 1e-4, "limit={limit}");
        assert!(dm.distortion_derivative(0.5, &[1.0, 0.02]).is_some());
    }
}
