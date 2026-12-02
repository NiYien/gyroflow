// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2026 Adrian <adrian.eddy at gmail>

float get_param(float row, float idx);
float get_mesh_data(int idx);
float map_coord(float x, float in_min, float in_max, float out_min, float out_max);

// Generic polynomial fisheye projection — proto's `GenericPolynomial` variant.
//   r_normalized = k0*theta + k1*theta^2 + k2*theta^3 + ... + k11*theta^12
// Calibrations shorter than 12 terms ride on zero-padded trailing slots.

vec2 undistort_point(vec2 pos) {
    if (params.k1.x == 0.0 && params.k1.y == 0.0 && params.k1.z == 0.0 && params.k1.w == 0.0
     && params.k2.x == 0.0 && params.k2.y == 0.0 && params.k2.z == 0.0 && params.k2.w == 0.0
     && params.k3.x == 0.0 && params.k3.y == 0.0 && params.k3.z == 0.0 && params.k3.w == 0.0) return pos;

    float theta_d = length(pos);
    if (theta_d <= 1e-6) return pos;

    bool converged = false;
    float theta = 0.0;

    for (int i = 0; i < 15; ++i) {
        float theta2  = theta * theta;
        float theta3  = theta2 * theta;
        float theta4  = theta2 * theta2;
        float theta5  = theta2 * theta3;
        float theta6  = theta3 * theta3;
        float theta7  = theta3 * theta4;
        float theta8  = theta4 * theta4;
        float theta9  = theta4 * theta5;
        float theta10 = theta5 * theta5;
        float theta11 = theta5 * theta6;

        float k0          = params.k1.x;
        float k1_theta1   = params.k1.y * theta;
        float k2_theta2   = params.k1.z * theta2;
        float k3_theta3   = params.k1.w * theta3;
        float k4_theta4   = params.k2.x * theta4;
        float k5_theta5   = params.k2.y * theta5;
        float k6_theta6   = params.k2.z * theta6;
        float k7_theta7   = params.k2.w * theta7;
        float k8_theta8   = params.k3.x * theta8;
        float k9_theta9   = params.k3.y * theta9;
        float k10_theta10 = params.k3.z * theta10;
        float k11_theta11 = params.k3.w * theta11;

        float fx = theta * (k0 + k1_theta1 + k2_theta2 + k3_theta3 + k4_theta4 + k5_theta5 + k6_theta6 + k7_theta7 + k8_theta8 + k9_theta9 + k10_theta10 + k11_theta11) - theta_d;
        float fp = k0 + 2.0 * k1_theta1 + 3.0 * k2_theta2 + 4.0 * k3_theta3 + 5.0 * k4_theta4 + 6.0 * k5_theta5 + 7.0 * k6_theta6 + 8.0 * k7_theta7 + 9.0 * k8_theta8 + 10.0 * k9_theta9 + 11.0 * k10_theta10 + 12.0 * k11_theta11;

        if (abs(fp) < 1e-12) break;
        float theta_fix = clamp(fx / fp, -0.9, 0.9);
        theta -= theta_fix;
        if (abs(theta_fix) < 1e-6) {
            converged = true;
            break;
        }
    }

    if (!converged || !(theta > 0.0 && theta < 3.14159265359)) {
        return vec2(-99999.0, -99999.0);
    }

    // Clamp the angle just under tan()'s 90 deg asymptote and continue the radius linearly past it
    const float TMAX = 1.5533;
    const float tt = 57.14902;
    float rr = theta < TMAX ? tan(theta) : tt + (theta - TMAX) * (1.0 + tt * tt);
    if (params.r_limit > 0.0 && rr > params.r_limit) {
        return vec2(-99999.0, -99999.0);
    }

    return pos * (rr / theta_d);
}

vec2 distort_point(float x, float y, float z) {
    if (params.k1.x == 0.0 && params.k1.y == 0.0 && params.k1.z == 0.0 && params.k1.w == 0.0
     && params.k2.x == 0.0 && params.k2.y == 0.0 && params.k2.z == 0.0 && params.k2.w == 0.0
     && params.k3.x == 0.0 && params.k3.y == 0.0 && params.k3.z == 0.0 && params.k3.w == 0.0) {
        return z > 1e-9 ? vec2(x, y) / z : vec2(x, y) * 1e9;
    }

    vec2 xy = vec2(x, y);
    float r = length(xy);
    if (r < 1e-12) return xy;

    float theta = atan(r, z);
    float theta2  = theta * theta;
    float theta3  = theta2 * theta;
    float theta4  = theta2 * theta2;
    float theta5  = theta2 * theta3;
    float theta6  = theta3 * theta3;
    float theta7  = theta3 * theta4;
    float theta8  = theta4 * theta4;
    float theta9  = theta4 * theta5;
    float theta10 = theta5 * theta5;
    float theta11 = theta5 * theta6;
    float theta12 = theta6 * theta6;

    float theta_d = theta   * params.k1.x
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

const int GRID_SIZE = 9;
float a[GRID_SIZE]; float b[GRID_SIZE]; float c[GRID_SIZE]; float d[GRID_SIZE];
float alpha[GRID_SIZE]; float mu[GRID_SIZE]; float z[GRID_SIZE];
void cubic_spline_coefficients(float mesh[GRID_SIZE], int step_, int offset, float size, int n) {
    float h = size / float(n - 1);
    float inv_h = 1.0 / h;
    float three_inv_h = 3.0 * inv_h;
    float h_over_3 = h / 3.0;
    float inv_3h = 1.0 / (3.0 * h);
    for (int i = 0; i < n; i++) { a[i] = mesh[(i + offset) * step_]; }
    for (int i = 1; i < n - 1; i++) { alpha[i] = three_inv_h * (a[i + 1] - 2.0 * a[i] + a[i - 1]); }

    mu[0] = 0.0;
    z[0] = 0.0;

    for (int i = 1; i < n - 1; i++) {
        mu[i] = 1.0 / (4.0 - mu[i - 1]);
        z[i] = (alpha[i] * inv_h - z[i - 1]) * mu[i];
    }

    c[n - 1] = 0.0;

    for (int j = n - 2; j >= 0; j--) {
        c[j] = z[j] - mu[j] * c[j + 1];
        b[j] = (a[j + 1] - a[j]) * inv_h - h_over_3 * (c[j + 1] + 2.0 * c[j]);
        d[j] = (c[j + 1] - c[j]) * inv_3h;
    }
}
float cubic_spline_interpolate2(int n, float x, float size) {
    if (x <= 0.0) {
        return a[0] + b[0] * x;
    }
    if (x >= size) {
        float h = size / float(n - 1);
        float slope = b[n - 2] + 2.0 * c[n - 2] * h + 3.0 * d[n - 2] * h * h;
        return a[n - 1] + slope * (x - size);
    }
    int i = int(max(0.0, min(float(n - 2), (float(n - 1) * x / size))));
    float dx = x - size * float(i) / float(n - 1);
    return a[i] + b[i] * dx + c[i] * dx * dx + d[i] * dx * dx * dx;
}
float bivariate_spline_interpolate(int base, float size_x, float size_y, int mesh_offset, int n, float x, float y) {
    float intermediate_values[GRID_SIZE];

    int i = int(max(0.0, min(float(GRID_SIZE - 2), (float(GRID_SIZE - 1) * x / size_x))));
    float dx = x - size_x * float(i) / float(GRID_SIZE - 1);
    float dx2 = dx * dx;
    int block_ = GRID_SIZE * 4;
    int offs = base + 9 + GRID_SIZE * GRID_SIZE * 2 + (block_ * GRID_SIZE * mesh_offset) + i;

    for (int j = 0; j < GRID_SIZE; j++) {
        intermediate_values[j] = get_mesh_data(offs + GRID_SIZE * 0 + (j * block_))
                               + get_mesh_data(offs + GRID_SIZE * 1 + (j * block_)) * dx
                               + get_mesh_data(offs + GRID_SIZE * 2 + (j * block_)) * dx2
                               + get_mesh_data(offs + GRID_SIZE * 3 + (j * block_)) * dx2 * dx;
    }

    cubic_spline_coefficients(intermediate_values, 1, 0, size_y, GRID_SIZE);
    return cubic_spline_interpolate2(GRID_SIZE, y, size_y);
}
vec2 interpolate_mesh(int base, int width, int height, vec2 pos) {
    return vec2(
        bivariate_spline_interpolate(base, float(width), float(height), 0, GRID_SIZE, pos.x, pos.y),
        bivariate_spline_interpolate(base, float(width), float(height), 1, GRID_SIZE, pos.x, pos.y)
    );
}

vec2 process_coord(vec2 uv, float idx) {
    if (get_mesh_data(0) > 10.0) {
        vec2 mesh_size = vec2(get_mesh_data(3), get_mesh_data(4));
        vec2 origin    = vec2(get_mesh_data(5), get_mesh_data(6));
        vec2 crop_size = vec2(get_mesh_data(7), get_mesh_data(8));

        if (bool(params.flags & 128)) { uv.y = params.height - uv.y; } // framebuffer inverted

        uv.x = map_coord(uv.x, 0.0, params.width,  origin.x, origin.x + crop_size.x);
        uv.y = map_coord(uv.y, 0.0, params.height, origin.y, origin.y + crop_size.y);

        vec2 q = uv;
        uv = interpolate_mesh(0, int(mesh_size.x), int(mesh_size.y), q);
        // The 9x9 inverse mesh is only approximate for large warps, refine against the camera's forward mesh (fwd(p) = q).
        int o = int(get_mesh_data(0));
        int fwd = o + 4 + 2 * int(max(get_mesh_data(o), 0.0));
        if (get_mesh_data(fwd) > 10.0) {
            for (int it = 0; it < 2; it++) {
                vec2 delta = q - interpolate_mesh(fwd, int(mesh_size.x), int(mesh_size.y), uv);
                uv += delta;
                if (dot(delta, delta) < 0.0625) { break; }
            }
        }

        uv.x = map_coord(uv.x, origin.x, origin.x + crop_size.x, 0.0, params.width);
        uv.y = map_coord(uv.y, origin.y, origin.y + crop_size.y, 0.0, params.height);

        if (bool(params.flags & 128)) { uv.y = params.height - uv.y; } // framebuffer inverted
    }

    // FocalPlaneDistortion
    if (get_mesh_data(0) > 0.0 && get_mesh_data(int(get_mesh_data(0))) > 0.0) {
        int o = int(get_mesh_data(0)); // offset to focal plane distortion data

        vec2 mesh_size = vec2(get_mesh_data(3), get_mesh_data(4));
        vec2 origin    = vec2(get_mesh_data(5), get_mesh_data(6));
        vec2 crop_size = vec2(get_mesh_data(7), get_mesh_data(8));
        float stblz_grid = get_mesh_data(o + 2) > 0.0 ? get_mesh_data(o + 2) : mesh_size.y / 8.0; // band height comes with the table

        if (bool(params.flags & 128)) { uv.y = params.height - uv.y; } // framebuffer inverted

        uv.x = map_coord(uv.x, 0.0, params.width,  origin.x, origin.x + crop_size.x);
        uv.y = map_coord(uv.y, 0.0, params.height, origin.y, origin.y + crop_size.y);

        // The shear of every band above this one in full, and of this one down to the row.
        int idx = min(7, max(0, int(floor(uv.y / stblz_grid))));
        float delta = uv.y - stblz_grid * float(idx);
        vec2 shift = vec2(0.0);
        for (int j = 0; j < 8; j++) {
            float w = j < idx ? stblz_grid : (j == idx ? delta : 0.0);
            shift += vec2(get_mesh_data(o + 4 + j * 2 + 0), get_mesh_data(o + 4 + j * 2 + 1)) * w;
        }
        uv -= shift;

        uv.x = map_coord(uv.x, origin.x, origin.x + crop_size.x, 0.0, params.width);
        uv.y = map_coord(uv.y, origin.y, origin.y + crop_size.y, 0.0, params.height);

        if (bool(params.flags & 128)) { uv.y = params.height - uv.y; } // framebuffer inverted
    }

    return uv;
}
