// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2026 Adrian <adrian.eddy at gmail>
//
// Generic polynomial fisheye projection — proto's `GenericPolynomial` variant.
// 12 terms (k0*theta + k1*theta^2 + ... + k11*theta^12) packed across k1.xyzw, k2.xyzw, k3.xyzw.
// Trailing zero slots are a mathematical no-op for shorter calibrations.

use crate::glam::{vec2, Vec2, Vec3};
use crate::types::*;

const TMAX: f32 = 1.5533; // ~89 deg
const TT: f32 = 57.14902; // tan(TMAX)

pub struct GenericPolynomial {}

impl GenericPolynomial {
    pub fn undistort_point(point: Vec2, params: &KernelParams) -> Vec2 {
        if params.k1.x == 0.0
            && params.k1.y == 0.0
            && params.k1.z == 0.0
            && params.k1.w == 0.0
            && params.k2.x == 0.0
            && params.k2.y == 0.0
            && params.k2.z == 0.0
            && params.k2.w == 0.0
            && params.k3.x == 0.0
            && params.k3.y == 0.0
            && params.k3.z == 0.0
            && params.k3.w == 0.0
        {
            return point;
        }

        const EPS: f32 = 1e-6;

        let theta_d = point.length();
        if theta_d <= EPS {
            return point;
        }

        let mut converged = false;
        let mut theta = 0.0_f32;

        let mut i = 0;
        while i < 15 {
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
            let k0 = params.k1.x;
            let k1_theta1 = params.k1.y * theta;
            let k2_theta2 = params.k1.z * theta2;
            let k3_theta3 = params.k1.w * theta3;
            let k4_theta4 = params.k2.x * theta4;
            let k5_theta5 = params.k2.y * theta5;
            let k6_theta6 = params.k2.z * theta6;
            let k7_theta7 = params.k2.w * theta7;
            let k8_theta8 = params.k3.x * theta8;
            let k9_theta9 = params.k3.y * theta9;
            let k10_theta10 = params.k3.z * theta10;
            let k11_theta11 = params.k3.w * theta11;

            let f = theta
                * (k0
                    + k1_theta1
                    + k2_theta2
                    + k3_theta3
                    + k4_theta4
                    + k5_theta5
                    + k6_theta6
                    + k7_theta7
                    + k8_theta8
                    + k9_theta9
                    + k10_theta10
                    + k11_theta11)
                - theta_d;
            let fp = k0
                + 2.0 * k1_theta1
                + 3.0 * k2_theta2
                + 4.0 * k3_theta3
                + 5.0 * k4_theta4
                + 6.0 * k5_theta5
                + 7.0 * k6_theta6
                + 8.0 * k7_theta7
                + 9.0 * k8_theta8
                + 10.0 * k9_theta9
                + 11.0 * k10_theta10
                + 12.0 * k11_theta11;

            if fp.abs() < 1e-12 {
                break;
            }
            let theta_fix = (f / fp).clamp(-0.9, 0.9);
            theta -= theta_fix;
            if theta_fix.abs() < EPS {
                converged = true;
                break;
            }
            i += 1;
        }

        if !converged || !(theta > 0.0 && theta < core::f32::consts::PI) {
            return vec2(-99999.0, -99999.0);
        }

        let rr = if theta < TMAX {
            theta.tan()
        } else {
            TT + (theta - TMAX) * (1.0 + TT * TT)
        };
        if params.r_limit > 0.0 && rr > params.r_limit {
            return vec2(-99999.0, -99999.0);
        }

        point * (rr / theta_d)
    }

    pub fn distort_point(point: Vec3, params: &KernelParams) -> Vec2 {
        if params.k1.x == 0.0
            && params.k1.y == 0.0
            && params.k1.z == 0.0
            && params.k1.w == 0.0
            && params.k2.x == 0.0
            && params.k2.y == 0.0
            && params.k2.z == 0.0
            && params.k2.w == 0.0
            && params.k3.x == 0.0
            && params.k3.y == 0.0
            && params.k3.z == 0.0
            && params.k3.w == 0.0
        {
            return if point.z > 1e-9 {
                vec2(point.x / point.z, point.y / point.z)
            } else {
                vec2(point.x * 1e9, point.y * 1e9)
            };
        }

        let xy = vec2(point.x, point.y);
        let r = xy.length();
        if r < 1e-12 {
            return xy;
        }

        let theta = r.atan2(point.z);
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

        let theta_d = theta * params.k1.x
            + theta2 * params.k1.y
            + theta3 * params.k1.z
            + theta4 * params.k1.w
            + theta5 * params.k2.x
            + theta6 * params.k2.y
            + theta7 * params.k2.z
            + theta8 * params.k2.w
            + theta9 * params.k3.x
            + theta10 * params.k3.y
            + theta11 * params.k3.z
            + theta12 * params.k3.w;

        xy * (theta_d / r)
    }

    #[cfg(not(target_arch = "spirv"))]
    pub fn adjust_lens_profile(
        _calib_w: &mut usize,
        _calib_h: &mut usize, /*, lens_model: &mut String*/
    ) {
    }
}
