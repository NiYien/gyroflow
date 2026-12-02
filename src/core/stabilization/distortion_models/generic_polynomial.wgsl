// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2026 Adrian <adrian.eddy at gmail>
//
// Generic polynomial fisheye projection — proto's `GenericPolynomial` variant.
//   r_normalized = k0*theta + k1*theta^2 + k2*theta^3 + ... + k11*theta^12
// (dimensionless, k0 ~= 1.0 for paraxial). Output pixels = r_normalized * f_px;
// the main kernel multiplies by params.f after this function returns.
// Calibrations shorter than 12 terms ride on zero-padded trailing slots.

fn undistort_point(pos: vec2<f32>) -> vec2<f32> {
    if (params.k1.x == 0.0 && params.k1.y == 0.0 && params.k1.z == 0.0 && params.k1.w == 0.0
     && params.k2.x == 0.0 && params.k2.y == 0.0 && params.k2.z == 0.0 && params.k2.w == 0.0
     && params.k3.x == 0.0 && params.k3.y == 0.0 && params.k3.z == 0.0 && params.k3.w == 0.0) { return pos; }

    let theta_d = length(pos);
    if (theta_d <= 1e-6) { return pos; }

    var converged = false;
    var theta: f32 = 0.0;

    for (var i: i32 = 0; i < 15; i = i + 1) {
        let theta2  = theta * theta;
        let theta3  = theta2 * theta;
        let theta4  = theta2 * theta2;
        let theta5  = theta2 * theta3;
        let theta6  = theta3 * theta3;
        let theta7  = theta3 * theta4;
        let theta8  = theta4 * theta4;
        let theta9  = theta4 * theta5;
        let theta10 = theta5 * theta5;
        let theta11 = theta5 * theta6;

        let k0          = params.k1.x;
        let k1_theta1   = params.k1.y * theta;
        let k2_theta2   = params.k1.z * theta2;
        let k3_theta3   = params.k1.w * theta3;
        let k4_theta4   = params.k2.x * theta4;
        let k5_theta5   = params.k2.y * theta5;
        let k6_theta6   = params.k2.z * theta6;
        let k7_theta7   = params.k2.w * theta7;
        let k8_theta8   = params.k3.x * theta8;
        let k9_theta9   = params.k3.y * theta9;
        let k10_theta10 = params.k3.z * theta10;
        let k11_theta11 = params.k3.w * theta11;

        let fx = theta * (k0 + k1_theta1 + k2_theta2 + k3_theta3 + k4_theta4 + k5_theta5 + k6_theta6 + k7_theta7 + k8_theta8 + k9_theta9 + k10_theta10 + k11_theta11) - theta_d;
        let fp = k0 + 2.0 * k1_theta1 + 3.0 * k2_theta2 + 4.0 * k3_theta3 + 5.0 * k4_theta4 + 6.0 * k5_theta5 + 7.0 * k6_theta6 + 8.0 * k7_theta7 + 9.0 * k8_theta8 + 10.0 * k9_theta9 + 11.0 * k10_theta10 + 12.0 * k11_theta11;

        if (abs(fp) < 1e-12) { break; }
        let theta_fix = clamp(fx / fp, -0.9, 0.9);
        theta = theta - theta_fix;
        if (abs(theta_fix) < 1e-6) {
            converged = true;
            break;
        }
    }

    if (!converged || !(theta > 0.0 && theta < 3.14159265359)) {
        return vec2<f32>(-99999.0, -99999.0);
    }

    // Clamp the angle just under tan()'s 90 deg asymptote and continue the radius linearly past it
    let TMAX = 1.5533;
    let tt = 57.14902;
    var rr: f32;
    if (theta < TMAX) { rr = tan(theta); } else { rr = tt + (theta - TMAX) * (1.0 + tt * tt); }
    if (params.r_limit > 0.0 && rr > params.r_limit) {
        return vec2<f32>(-99999.0, -99999.0);
    }

    return pos * (rr / theta_d);
}

fn distort_point(x: f32, y: f32, z: f32) -> vec2<f32> {
    if (params.k1.x == 0.0 && params.k1.y == 0.0 && params.k1.z == 0.0 && params.k1.w == 0.0
     && params.k2.x == 0.0 && params.k2.y == 0.0 && params.k2.z == 0.0 && params.k2.w == 0.0
     && params.k3.x == 0.0 && params.k3.y == 0.0 && params.k3.z == 0.0 && params.k3.w == 0.0) {
        if (z > 1e-9) { return vec2<f32>(x, y) / z; }
        return vec2<f32>(x, y) * 1e9;
    }

    let xy = vec2<f32>(x, y);
    let r = length(xy);
    if (r < 1e-12) { return xy; }

    let theta = atan2(r, z);
    let theta2  = theta * theta;
    let theta3  = theta2 * theta;
    let theta4  = theta2 * theta2;
    let theta5  = theta2 * theta3;
    let theta6  = theta3 * theta3;
    let theta7  = theta3 * theta4;
    let theta8  = theta4 * theta4;
    let theta9  = theta4 * theta5;
    let theta10 = theta5 * theta5;
    let theta11 = theta5 * theta6;
    let theta12 = theta6 * theta6;

    let theta_d = theta   * params.k1.x
                + theta2  * params.k1.y
                + theta3  * params.k1.z
                + theta4  * params.k1.w
                + theta5  * params.k2.x
                + theta6  * params.k2.y
                + theta7  * params.k2.z
                + theta8  * params.k2.w
                + theta9  * params.k3.x
                + theta10 * params.k3.y
                + theta11 * params.k3.z
                + theta12 * params.k3.w;

    return xy * (theta_d / r);
}
