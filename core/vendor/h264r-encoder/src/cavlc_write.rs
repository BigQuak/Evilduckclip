//! Bit-exact CAVLC residual block writer (ITU-T H.264 Clause 9.2).

use h264r_common::bits::BitWriter;
use h264r_common::tables::cavlc::{
    COEFF_TOKEN_CODE, COEFF_TOKEN_LEN, RUN_BEFORE_CODE, RUN_BEFORE_LEN, TOTAL_ZEROS_4X4_CODE,
    TOTAL_ZEROS_4X4_LEN, TOTAL_ZEROS_CHROMA_DC_CODE, TOTAL_ZEROS_CHROMA_DC_LEN, nc_to_table_idx,
};

/// Encode one CAVLC residual block from `coeffs[0..max_num_coeff]` in scan order.
///
/// Returns `total_coeff` (number of non-zero coefficients written).
pub fn encode_cavlc_block(w: &mut BitWriter, nc: i8, max_num_coeff: usize, coeffs: &[i32]) -> u8 {
    let mut nz_levels = [0i32; 16];
    let mut nz_pos = [0usize; 16];
    let mut total_coeff = 0usize;

    for (pos, &c) in coeffs.iter().take(max_num_coeff).enumerate() {
        if c != 0 {
            nz_levels[total_coeff] = c;
            nz_pos[total_coeff] = pos;
            total_coeff += 1;
        }
    }

    let tbl = nc_to_table_idx(nc);
    if total_coeff == 0 {
        let len = COEFF_TOKEN_LEN[tbl][0][0];
        let code = u32::from(COEFF_TOKEN_CODE[tbl][0][0]);
        w.write_bits(code, len);
        return 0;
    }

    // Count trailing ones (at most 3, scanning backwards from highest frequency).
    let mut trailing_ones = 0usize;
    for i in (0..total_coeff).rev() {
        if trailing_ones < 3 && nz_levels[i].abs() == 1 {
            trailing_ones += 1;
        } else {
            break;
        }
    }

    // 1. coeff_token.
    let ct_len = COEFF_TOKEN_LEN[tbl][trailing_ones][total_coeff];
    let ct_code = u32::from(COEFF_TOKEN_CODE[tbl][trailing_ones][total_coeff]);
    w.write_bits(ct_code, ct_len);

    // 2. Trailing ones signs (in reverse scan order).
    for i in 0..trailing_ones {
        let lev = nz_levels[total_coeff - 1 - i];
        w.write_bit(lev < 0);
    }

    // 3. Remaining non-zero levels in reverse scan order.
    let mut suffix_length: u8 = if total_coeff > 10 && trailing_ones < 3 {
        1
    } else {
        0
    };
    for rev_i in trailing_ones..total_coeff {
        let level = nz_levels[total_coeff - 1 - rev_i];
        let mut level_code = if level > 0 {
            ((level as u32) << 1) - 2
        } else {
            (((-level) as u32) << 1) - 1
        };
        if rev_i == trailing_ones && trailing_ones < 3 {
            level_code -= 2;
        }

        let shift = u32::from(suffix_length);
        if (level_code >> shift) < 14 {
            let prefix = (level_code >> shift) as u8;
            if prefix > 0 {
                w.write_bits(0, prefix);
            }
            w.write_bit(true);
            if suffix_length > 0 {
                let mask = (1u32 << suffix_length) - 1;
                w.write_bits(level_code & mask, suffix_length);
            }
        } else if suffix_length == 0 && level_code < 30 {
            w.write_bits(0, 14);
            w.write_bit(true);
            w.write_bits(level_code - 14, 4);
        } else if suffix_length > 0 && (level_code >> shift) == 14 {
            w.write_bits(0, 14);
            w.write_bit(true);
            let mask = (1u32 << suffix_length) - 1;
            w.write_bits(level_code & mask, suffix_length);
        } else {
            let mut adj = level_code - (15u32 << shift);
            if suffix_length == 0 {
                adj -= 15;
            }
            let mut prefix = 15u8;
            let mut suffix_bits = 12u8;
            while adj >= (1u32 << suffix_bits) {
                adj -= 1u32 << suffix_bits;
                prefix += 1;
                suffix_bits += 1;
            }
            w.write_bits(0, prefix);
            w.write_bit(true);
            w.write_bits(adj, suffix_bits);
        }

        if suffix_length == 0 {
            suffix_length = 1;
        }
        let threshold = 3i32 << (suffix_length - 1);
        if level.abs() > threshold && suffix_length < 6 {
            suffix_length += 1;
        }
    }

    // 4. Total zeros.
    let last_pos = nz_pos[total_coeff - 1];
    let total_zeros = last_pos + 1 - total_coeff;
    if total_coeff < max_num_coeff {
        if max_num_coeff == 4 {
            let len = TOTAL_ZEROS_CHROMA_DC_LEN[total_coeff - 1][total_zeros];
            let code = u32::from(TOTAL_ZEROS_CHROMA_DC_CODE[total_coeff - 1][total_zeros]);
            w.write_bits(code, len);
        } else {
            let len = TOTAL_ZEROS_4X4_LEN[total_coeff - 1][total_zeros];
            let code = u32::from(TOTAL_ZEROS_4X4_CODE[total_coeff - 1][total_zeros]);
            w.write_bits(code, len);
        }
    }

    // 5. Run before each non-zero coefficient (reverse scan order).
    let mut zeros_left = total_zeros;
    for i in (1..total_coeff).rev() {
        if zeros_left == 0 {
            break;
        }
        let run = nz_pos[i] - nz_pos[i - 1] - 1;
        let row = (zeros_left - 1).min(6);
        let len = RUN_BEFORE_LEN[row][run];
        let code = u32::from(RUN_BEFORE_CODE[row][run]);
        w.write_bits(code, len);
        zeros_left -= run;
    }

    total_coeff as u8
}
