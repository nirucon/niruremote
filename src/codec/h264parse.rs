//! Just enough H.264 bitstream handling for the VA-API codec: Annex B
//! splitting, emulation prevention, exp-Golomb, SPS/PPS/slice header
//! parsing, POC and reference picture bookkeeping for progressive streams
//! without B slices, and writing the SPS/PPS our encoder sends.
//!
//! Everything here is plain data and is tested without a GPU.

/// Split an Annex B byte stream into NAL units (without start codes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut zeros = 0usize;
    for (index, &byte) in data.iter().enumerate() {
        if byte == 1 && zeros >= 2 {
            starts.push(index + 1);
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    let mut units = Vec::with_capacity(starts.len());
    for (number, &start) in starts.iter().enumerate() {
        let mut end = starts
            .get(number + 1)
            .map(|next| next - 3)
            .unwrap_or(data.len());
        // Trailing zero bytes belong to the next start code (zero_byte).
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            units.push(&data[start..end]);
        }
    }
    units
}

/// Remove emulation prevention bytes (00 00 03 -> 00 00) from at most
/// `limit` input bytes.
pub fn unescape(data: &[u8], limit: usize) -> Vec<u8> {
    let data = &data[..data.len().min(limit)];
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0usize;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// Insert emulation prevention bytes into an RBSP.
pub fn escape(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0usize;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
}

pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

const TRUNCATED: &str = "H.264 header truncated";

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> BitReader<'a> {
        BitReader { data, pos: 0 }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn bit(&mut self) -> Result<u32, String> {
        let byte = *self.data.get(self.pos / 8).ok_or(TRUNCATED)?;
        let bit = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Ok(bit as u32)
    }

    pub fn flag(&mut self) -> Result<bool, String> {
        Ok(self.bit()? == 1)
    }

    pub fn bits(&mut self, count: u32) -> Result<u32, String> {
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Ok(value)
    }

    pub fn ue(&mut self) -> Result<u32, String> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err("H.264 exp-Golomb code too long".into());
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        Ok(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }

    pub fn se(&mut self) -> Result<i32, String> {
        let code = self.ue()? as i64;
        Ok(if code & 1 == 1 {
            ((code + 1) / 2) as i32
        } else {
            (-(code / 2)) as i32
        })
    }

    /// True when data other than the rbsp stop bit and its padding follows.
    pub fn more_rbsp_data(&self) -> bool {
        let Some(last) = self.data.iter().rposition(|&byte| byte != 0) else {
            return false;
        };
        let stop = last * 8 + 7 - self.data[last].trailing_zeros() as usize;
        self.pos < stop
    }
}

#[derive(Default)]
pub struct BitWriter {
    out: Vec<u8>,
    current: u8,
    used: u32,
}

impl BitWriter {
    pub fn put(&mut self, value: u32, count: u32) {
        for shift in (0..count).rev() {
            self.current = (self.current << 1) | ((value >> shift) & 1) as u8;
            self.used += 1;
            if self.used == 8 {
                self.out.push(self.current);
                self.current = 0;
                self.used = 0;
            }
        }
    }

    pub fn flag(&mut self, value: bool) {
        self.put(value as u32, 1);
    }

    pub fn ue(&mut self, value: u32) {
        let code = value as u64 + 1;
        let length = 64 - code.leading_zeros();
        self.put(0, length - 1);
        for shift in (0..length).rev() {
            self.put(((code >> shift) & 1) as u32, 1);
        }
    }

    pub fn se(&mut self, value: i32) {
        let code = if value > 0 {
            value as u32 * 2 - 1
        } else {
            (-(value as i64) * 2) as u32
        };
        self.ue(code);
    }

    /// rbsp_trailing_bits and the finished RBSP.
    pub fn finish(mut self) -> Vec<u8> {
        self.put(1, 1);
        while self.used != 0 {
            self.put(0, 1);
        }
        self.out
    }
}

/// A NAL unit with a four byte start code, emulation prevention applied.
pub fn nal(header: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1, header];
    escape(rbsp, &mut out);
    out
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sps {
    pub id: u32,
    pub profile_idc: u8,
    pub level_idc: u8,
    pub chroma_format_idc: u32,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    pub log2_max_poc_lsb: u32,
    pub delta_pic_order_always_zero: bool,
    pub max_num_ref_frames: u32,
    pub gaps_allowed: bool,
    pub width_mbs: u32,
    pub height_mbs: u32,
    pub frame_mbs_only: bool,
    pub direct_8x8_inference: bool,
    /// Left, right, top, bottom crop in luma pixels.
    pub crop: [u32; 4],
}

impl Sps {
    pub fn max_frame_num(&self) -> u32 {
        1 << self.log2_max_frame_num
    }
    pub fn width(&self) -> u32 {
        self.width_mbs * 16 - self.crop[0] - self.crop[1]
    }
    pub fn height(&self) -> u32 {
        self.height_mbs * 16 - self.crop[2] - self.crop[3]
    }
}

pub fn parse_sps(rbsp: &[u8]) -> Result<Sps, String> {
    let mut r = BitReader::new(rbsp);
    let profile_idc = r.bits(8)? as u8;
    r.bits(8)?; // constraint flags
    let level_idc = r.bits(8)? as u8;
    let id = r.ue()?;
    if id > 31 {
        return Err(format!("SPS id {id} out of range"));
    }
    let mut chroma_format_idc = 1;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.bit()?; // separate_colour_plane_flag
        }
        let depth_luma = r.ue()?;
        let depth_chroma = r.ue()?;
        if depth_luma != 0 || depth_chroma != 0 {
            return Err("H.264 bit depth above 8 is not supported".into());
        }
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.flag()? {
            return Err("H.264 scaling matrices are not supported".into());
        }
    }
    if chroma_format_idc != 1 {
        return Err(format!(
            "H.264 chroma format {chroma_format_idc} is not supported (4:2:0 only)"
        ));
    }
    let log2_max_frame_num = r.ue()? + 4;
    let poc_type = r.ue()?;
    let mut log2_max_poc_lsb = 0;
    let mut delta_pic_order_always_zero = false;
    match poc_type {
        0 => log2_max_poc_lsb = r.ue()? + 4,
        1 => {
            delta_pic_order_always_zero = r.flag()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        2 => {}
        other => return Err(format!("bad pic_order_cnt_type {other}")),
    }
    let max_num_ref_frames = r.ue()?;
    let gaps_allowed = r.flag()?;
    let width_mbs = r.ue()? + 1;
    let map_units = r.ue()? + 1;
    let frame_mbs_only = r.flag()?;
    if !frame_mbs_only {
        return Err("interlaced H.264 is not supported".into());
    }
    let direct_8x8_inference = r.flag()?;
    let mut crop = [0u32; 4];
    if r.flag()? {
        for value in crop.iter_mut() {
            *value = r.ue()? * 2;
        }
    }
    let sps = Sps {
        id,
        profile_idc,
        level_idc,
        chroma_format_idc,
        log2_max_frame_num,
        poc_type,
        log2_max_poc_lsb,
        delta_pic_order_always_zero,
        max_num_ref_frames,
        gaps_allowed,
        width_mbs,
        height_mbs: map_units,
        frame_mbs_only,
        direct_8x8_inference,
        crop,
    };
    if sps.crop[0] + sps.crop[1] >= width_mbs * 16 || sps.crop[2] + sps.crop[3] >= map_units * 16 {
        return Err("H.264 cropping larger than the picture".into());
    }
    Ok(sps)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub entropy_coding_mode: bool,
    pub bottom_field_pic_order_present: bool,
    pub num_ref_idx_l0_default_minus1: u32,
    pub num_ref_idx_l1_default_minus1: u32,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u32,
    pub pic_init_qp_minus26: i32,
    pub pic_init_qs_minus26: i32,
    pub chroma_qp_index_offset: i32,
    pub deblocking_filter_control_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
    pub transform_8x8_mode: bool,
    pub second_chroma_qp_index_offset: i32,
}

pub fn parse_pps(rbsp: &[u8]) -> Result<Pps, String> {
    let mut r = BitReader::new(rbsp);
    let id = r.ue()?;
    let sps_id = r.ue()?;
    if id > 255 || sps_id > 31 {
        return Err("PPS id out of range".into());
    }
    let entropy_coding_mode = r.flag()?;
    let bottom_field_pic_order_present = r.flag()?;
    if r.ue()? != 0 {
        return Err("H.264 slice groups (FMO) are not supported".into());
    }
    let num_ref_idx_l0_default_minus1 = r.ue()?;
    let num_ref_idx_l1_default_minus1 = r.ue()?;
    if num_ref_idx_l0_default_minus1 > 31 || num_ref_idx_l1_default_minus1 > 31 {
        return Err("PPS reference count out of range".into());
    }
    let weighted_pred = r.flag()?;
    let weighted_bipred_idc = r.bits(2)?;
    let pic_init_qp_minus26 = r.se()?;
    let pic_init_qs_minus26 = r.se()?;
    let chroma_qp_index_offset = r.se()?;
    let deblocking_filter_control_present = r.flag()?;
    let constrained_intra_pred = r.flag()?;
    let redundant_pic_cnt_present = r.flag()?;
    let mut pps = Pps {
        id,
        sps_id,
        entropy_coding_mode,
        bottom_field_pic_order_present,
        num_ref_idx_l0_default_minus1,
        num_ref_idx_l1_default_minus1,
        weighted_pred,
        weighted_bipred_idc,
        pic_init_qp_minus26,
        pic_init_qs_minus26,
        chroma_qp_index_offset,
        deblocking_filter_control_present,
        constrained_intra_pred,
        redundant_pic_cnt_present,
        transform_8x8_mode: false,
        second_chroma_qp_index_offset: chroma_qp_index_offset,
    };
    if r.more_rbsp_data() {
        pps.transform_8x8_mode = r.flag()?;
        if r.flag()? {
            return Err("H.264 scaling matrices are not supported".into());
        }
        pps.second_chroma_qp_index_offset = r.se()?;
    }
    Ok(pps)
}

/// Memory management control operation: (operation, first value, second).
pub type Mmco = (u32, u32, u32);

#[derive(Clone, Debug, Default)]
pub struct Weights {
    pub luma_log2_denom: u32,
    pub chroma_log2_denom: u32,
    pub luma_flag: bool,
    pub chroma_flag: bool,
    pub luma: Vec<(i32, i32)>,
    pub chroma: Vec<[(i32, i32); 2]>,
}

#[derive(Clone, Debug, Default)]
pub struct SliceHeader {
    pub nal_ref_idc: u32,
    pub idr: bool,
    pub first_mb: u32,
    /// 0 P, 2 I (B, SP and SI are refused while parsing).
    pub slice_type: u32,
    pub pps_id: u32,
    pub frame_num: u32,
    pub idr_pic_id: u32,
    pub poc_lsb: u32,
    pub delta_poc_bottom: i32,
    pub num_ref_idx_l0_active_minus1: u32,
    /// (modification_of_pic_nums_idc, value) pairs for list 0.
    pub modifications: Vec<(u32, u32)>,
    pub weights: Option<Weights>,
    pub long_term_reference: bool,
    pub mmco: Option<Vec<Mmco>>,
    pub cabac_init_idc: u32,
    pub slice_qp_delta: i32,
    pub disable_deblocking_filter_idc: u32,
    pub slice_alpha_c0_offset_div2: i32,
    pub slice_beta_offset_div2: i32,
    /// Bits from the start of the NAL header to slice_data().
    pub header_bits: usize,
}

/// Parse a slice header from a NAL unit (header byte included, emulation
/// prevention still in place).
pub fn parse_slice_header(
    nal: &[u8],
    pps_of: impl Fn(u32) -> Option<Pps>,
    sps_of: impl Fn(u32) -> Option<Sps>,
) -> Result<(SliceHeader, Pps, Sps), String> {
    let first = *nal.first().ok_or(TRUNCATED)?;
    let nal_type = first & 0x1f;
    let rbsp = unescape(&nal[1..], 2048);
    let mut r = BitReader::new(&rbsp);
    let mut h = SliceHeader {
        nal_ref_idc: (first >> 5) as u32 & 3,
        idr: nal_type == 5,
        ..Default::default()
    };
    h.first_mb = r.ue()?;
    let slice_type = r.ue()? % 5;
    match slice_type {
        0 | 2 => {}
        1 => return Err("H.264 B slices are not supported".into()),
        _ => return Err("H.264 SP/SI slices are not supported".into()),
    }
    h.slice_type = slice_type;
    h.pps_id = r.ue()?;
    let pps =
        pps_of(h.pps_id).ok_or_else(|| format!("slice refers to unknown PPS {}", h.pps_id))?;
    let sps =
        sps_of(pps.sps_id).ok_or_else(|| format!("PPS refers to unknown SPS {}", pps.sps_id))?;
    if sps.poc_type == 1 {
        return Err("H.264 pic_order_cnt_type 1 is not supported".into());
    }
    h.frame_num = r.bits(sps.log2_max_frame_num)?;
    if h.idr {
        h.idr_pic_id = r.ue()?;
    }
    if sps.poc_type == 0 {
        h.poc_lsb = r.bits(sps.log2_max_poc_lsb)?;
        if pps.bottom_field_pic_order_present {
            h.delta_poc_bottom = r.se()?;
        }
    }
    if pps.redundant_pic_cnt_present && r.ue()? != 0 {
        return Err("H.264 redundant pictures are not supported".into());
    }
    h.num_ref_idx_l0_active_minus1 = pps.num_ref_idx_l0_default_minus1;
    if slice_type == 0 {
        if r.flag()? {
            h.num_ref_idx_l0_active_minus1 = r.ue()?;
            if h.num_ref_idx_l0_active_minus1 > 31 {
                return Err("H.264 reference count out of range".into());
            }
        }
        if r.flag()? {
            loop {
                let idc = r.ue()?;
                match idc {
                    0..=2 => h.modifications.push((idc, r.ue()?)),
                    3 => break,
                    _ => return Err("bad ref_pic_list_modification".into()),
                }
                if h.modifications.len() > 64 {
                    return Err("too many ref_pic_list_modification entries".into());
                }
            }
        }
        if pps.weighted_pred {
            let mut w = Weights {
                luma_log2_denom: r.ue()?,
                chroma_log2_denom: r.ue()?,
                ..Default::default()
            };
            for _ in 0..=h.num_ref_idx_l0_active_minus1 {
                let mut luma = (1 << w.luma_log2_denom, 0);
                if r.flag()? {
                    w.luma_flag = true;
                    luma = (r.se()?, r.se()?);
                }
                w.luma.push(luma);
                let default = (1 << w.chroma_log2_denom, 0);
                let mut chroma = [default; 2];
                if r.flag()? {
                    w.chroma_flag = true;
                    for entry in chroma.iter_mut() {
                        *entry = (r.se()?, r.se()?);
                    }
                }
                w.chroma.push(chroma);
            }
            h.weights = Some(w);
        }
    }
    if h.nal_ref_idc != 0 {
        if h.idr {
            r.bit()?; // no_output_of_prior_pics_flag
            h.long_term_reference = r.flag()?;
        } else if r.flag()? {
            let mut ops = Vec::new();
            loop {
                let op = r.ue()?;
                let entry = match op {
                    0 => break,
                    1 | 2 | 4 | 6 => (op, r.ue()?, 0),
                    3 => (op, r.ue()?, r.ue()?),
                    5 => (op, 0, 0),
                    _ => return Err("bad memory_management_control_operation".into()),
                };
                ops.push(entry);
                if ops.len() > 66 {
                    return Err("too many memory management operations".into());
                }
            }
            h.mmco = Some(ops);
        }
    }
    if pps.entropy_coding_mode && slice_type != 2 {
        h.cabac_init_idc = r.ue()?;
    }
    h.slice_qp_delta = r.se()?;
    if pps.deblocking_filter_control_present {
        h.disable_deblocking_filter_idc = r.ue()?;
        if h.disable_deblocking_filter_idc != 1 {
            h.slice_alpha_c0_offset_div2 = r.se()?;
            h.slice_beta_offset_div2 = r.se()?;
        }
    }
    h.header_bits = 8 + r.position();
    Ok((h, pps, sps))
}

/// A decoded picture kept for reference.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RefPic {
    pub slot: usize,
    pub frame_num: u32,
    pub long_term: bool,
    pub long_term_idx: u32,
    pub poc: i32,
}

/// Reference marking and POC state for progressive, P-only streams.
#[derive(Default)]
pub struct Dpb {
    pub refs: Vec<RefPic>,
    max_long_term_idx: Option<u32>,
    prev_poc_msb: i32,
    prev_poc_lsb: i32,
    prev_frame_num: u32,
    prev_frame_num_offset: i64,
    seen_idr: bool,
}

impl Dpb {
    pub fn clear(&mut self) {
        *self = Dpb::default();
    }

    pub fn ready(&self) -> bool {
        self.seen_idr
    }

    /// Picture order count of the current picture (frames: top == bottom
    /// unless delta_pic_order_cnt_bottom says otherwise; returns top).
    pub fn poc(&self, h: &SliceHeader, sps: &Sps) -> (i32, i32) {
        if sps.poc_type == 0 {
            let (prev_msb, prev_lsb) = if h.idr {
                (0, 0)
            } else {
                (self.prev_poc_msb, self.prev_poc_lsb)
            };
            let max = 1i32 << sps.log2_max_poc_lsb;
            let lsb = h.poc_lsb as i32;
            let msb = if lsb < prev_lsb && prev_lsb - lsb >= max / 2 {
                prev_msb + max
            } else if lsb > prev_lsb && lsb - prev_lsb > max / 2 {
                prev_msb - max
            } else {
                prev_msb
            };
            let top = msb + lsb;
            (top, top + h.delta_poc_bottom)
        } else {
            let offset = self.frame_num_offset(h, sps);
            let poc = if h.idr {
                0
            } else {
                let value = 2 * (offset + h.frame_num as i64);
                if h.nal_ref_idc == 0 { value - 1 } else { value }
            };
            (poc as i32, poc as i32)
        }
    }

    fn frame_num_offset(&self, h: &SliceHeader, sps: &Sps) -> i64 {
        if h.idr {
            0
        } else if self.prev_frame_num > h.frame_num {
            self.prev_frame_num_offset + sps.max_frame_num() as i64
        } else {
            self.prev_frame_num_offset
        }
    }

    fn pic_num(&self, pic: &RefPic, current_frame_num: u32, max_frame_num: u32) -> i64 {
        if pic.frame_num > current_frame_num {
            pic.frame_num as i64 - max_frame_num as i64
        } else {
            pic.frame_num as i64
        }
    }

    /// Reference list 0 of a P slice, modifications applied, at most
    /// `num_ref_idx_l0_active_minus1 + 1` entries.
    pub fn list0(&self, h: &SliceHeader, sps: &Sps) -> Result<Vec<RefPic>, String> {
        let max_frame_num = sps.max_frame_num();
        let mut short: Vec<RefPic> = self.refs.iter().copied().filter(|p| !p.long_term).collect();
        short.sort_by_key(|p| -self.pic_num(p, h.frame_num, max_frame_num));
        let mut long: Vec<RefPic> = self.refs.iter().copied().filter(|p| p.long_term).collect();
        long.sort_by_key(|p| p.long_term_idx);
        let active = h.num_ref_idx_l0_active_minus1 as usize + 1;
        let mut list: Vec<RefPic> = short.into_iter().chain(long).take(active).collect();
        let mut pred = h.frame_num as i64;
        let max = max_frame_num as i64;
        for (index, &(idc, value)) in h.modifications.iter().enumerate() {
            let pic = if idc < 2 {
                let diff = value as i64 + 1;
                let mut no_wrap = if idc == 0 { pred - diff } else { pred + diff };
                if no_wrap < 0 {
                    no_wrap += max;
                } else if no_wrap >= max {
                    no_wrap -= max;
                }
                pred = no_wrap;
                let target = if no_wrap > h.frame_num as i64 {
                    no_wrap - max
                } else {
                    no_wrap
                };
                self.refs
                    .iter()
                    .find(|p| !p.long_term && self.pic_num(p, h.frame_num, max_frame_num) == target)
            } else {
                self.refs
                    .iter()
                    .find(|p| p.long_term && p.long_term_idx == value)
            };
            let pic = *pic.ok_or("reference list modification names a missing picture")?;
            list.insert(index.min(list.len()), pic);
            let mut position = index + 1;
            while position < list.len() {
                if list[position].slot == pic.slot {
                    list.remove(position);
                } else {
                    position += 1;
                }
            }
            list.truncate(active);
        }
        Ok(list)
    }

    /// Update POC state and reference marking after decoding a picture.
    pub fn finish(&mut self, h: &SliceHeader, sps: &Sps, slot: usize, poc: (i32, i32)) {
        let max_frame_num = sps.max_frame_num();
        let mut mmco5 = false;
        let mut current = RefPic {
            slot,
            frame_num: h.frame_num,
            long_term: false,
            long_term_idx: 0,
            poc: poc.0.min(poc.1),
        };
        let frame_num_offset = self.frame_num_offset(h, sps);
        if h.nal_ref_idc != 0 {
            if h.idr {
                self.refs.clear();
                self.seen_idr = true;
                if h.long_term_reference {
                    current.long_term = true;
                    self.max_long_term_idx = Some(0);
                } else {
                    self.max_long_term_idx = None;
                }
            } else if let Some(ops) = &h.mmco {
                for &(op, a, b) in ops {
                    let pic_num_x = h.frame_num as i64 - (a as i64 + 1);
                    let short_x = |refs: &Vec<RefPic>, dpb: &Dpb| {
                        refs.iter().position(|p| {
                            !p.long_term && dpb.pic_num(p, h.frame_num, max_frame_num) == pic_num_x
                        })
                    };
                    match op {
                        1 => {
                            if let Some(index) = short_x(&self.refs, self) {
                                self.refs.remove(index);
                            }
                        }
                        2 => self.refs.retain(|p| !(p.long_term && p.long_term_idx == a)),
                        3 => {
                            if let Some(index) = short_x(&self.refs, self) {
                                let slot_x = self.refs[index].slot;
                                self.refs.retain(|p| {
                                    !(p.long_term && p.long_term_idx == b && p.slot != slot_x)
                                });
                                if let Some(pic) = self.refs.iter_mut().find(|p| p.slot == slot_x) {
                                    pic.long_term = true;
                                    pic.long_term_idx = b;
                                }
                            }
                        }
                        4 => {
                            self.max_long_term_idx = a.checked_sub(1);
                            let max = self.max_long_term_idx;
                            self.refs.retain(|p| {
                                !p.long_term || max.is_some_and(|max| p.long_term_idx <= max)
                            });
                        }
                        5 => {
                            self.refs.clear();
                            self.max_long_term_idx = None;
                            mmco5 = true;
                        }
                        6 => {
                            self.refs.retain(|p| !(p.long_term && p.long_term_idx == a));
                            current.long_term = true;
                            current.long_term_idx = a;
                        }
                        _ => {}
                    }
                }
            } else {
                let limit = sps.max_num_ref_frames.max(1) as usize;
                if self.refs.len() >= limit {
                    let oldest = self
                        .refs
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| !p.long_term)
                        .min_by_key(|(_, p)| self.pic_num(p, h.frame_num, max_frame_num))
                        .map(|(index, _)| index);
                    if let Some(index) = oldest {
                        self.refs.remove(index);
                    }
                }
            }
            if mmco5 {
                current.frame_num = 0;
                current.poc = 0;
            }
            let limit = sps.max_num_ref_frames.max(1) as usize;
            while self.refs.len() >= limit {
                // A broken stream; keep the newest pictures.
                self.refs.remove(0);
            }
            self.refs.push(current);
            if sps.poc_type == 0 {
                if mmco5 {
                    self.prev_poc_msb = 0;
                    self.prev_poc_lsb = poc.0 - poc.0.min(poc.1);
                } else {
                    let max = 1i32 << sps.log2_max_poc_lsb;
                    self.prev_poc_lsb = poc.0.rem_euclid(max);
                    self.prev_poc_msb = poc.0 - self.prev_poc_lsb;
                }
            }
        }
        if mmco5 {
            self.prev_frame_num = 0;
            self.prev_frame_num_offset = 0;
        } else {
            self.prev_frame_num = h.frame_num;
            self.prev_frame_num_offset = frame_num_offset;
        }
    }
}

/// Parameters of the stream our encoder writes.
pub struct StreamParams {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub width_mbs: u32,
    pub height_mbs: u32,
    pub crop_right: u32,
    pub crop_bottom: u32,
    pub log2_max_frame_num: u32,
    pub cabac: bool,
    pub pic_init_qp: u32,
}

/// SPS: POC type 2, one reference frame, no reordering.
pub fn write_sps(p: &StreamParams) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.put(p.profile_idc as u32, 8);
    // constraint_set0/1 for constrained baseline, set1 for main.
    let constraints = match p.profile_idc {
        66 => 0b1100_0000,
        77 => 0b0100_0000,
        _ => 0,
    };
    w.put(constraints, 8);
    w.put(p.level_idc as u32, 8);
    w.ue(0);
    if p.profile_idc == 100 {
        w.ue(1); // chroma_format_idc
        w.ue(0);
        w.ue(0);
        w.flag(false);
        w.flag(false);
    }
    w.ue(p.log2_max_frame_num - 4);
    w.ue(2); // pic_order_cnt_type
    w.ue(1); // max_num_ref_frames
    w.flag(false);
    w.ue(p.width_mbs - 1);
    w.ue(p.height_mbs - 1);
    w.flag(true); // frame_mbs_only_flag
    w.flag(true); // direct_8x8_inference_flag
    let cropping = p.crop_right != 0 || p.crop_bottom != 0;
    w.flag(cropping);
    if cropping {
        w.ue(0);
        w.ue(p.crop_right / 2);
        w.ue(0);
        w.ue(p.crop_bottom / 2);
    }
    w.flag(true); // vui_parameters_present_flag
    w.flag(false); // aspect_ratio_info_present_flag
    w.flag(false); // overscan_info_present_flag
    w.flag(false); // video_signal_type_present_flag
    w.flag(false); // chroma_loc_info_present_flag
    w.flag(false); // timing_info_present_flag
    w.flag(false); // nal_hrd_parameters_present_flag
    w.flag(false); // vcl_hrd_parameters_present_flag
    w.flag(false); // pic_struct_present_flag
    w.flag(true); // bitstream_restriction_flag
    w.flag(true); // motion_vectors_over_pic_boundaries_flag
    w.ue(0);
    w.ue(0);
    w.ue(15);
    w.ue(15);
    w.ue(0); // max_num_reorder_frames
    w.ue(1); // max_dec_frame_buffering
    nal(0x67, &w.finish())
}

pub fn write_pps(p: &StreamParams) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.ue(0);
    w.ue(0);
    w.flag(p.cabac);
    w.flag(false);
    w.ue(0); // num_slice_groups_minus1
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0);
    w.flag(false);
    w.put(0, 2);
    w.se(p.pic_init_qp as i32 - 26);
    w.se(0);
    w.se(0);
    w.flag(true); // deblocking_filter_control_present_flag
    w.flag(false);
    w.flag(false);
    nal(0x68, &w.finish())
}

/// A slice header for the encoder's packed headers: start code, NAL header
/// and slice_header() without trailing bits. Returns the bytes (emulation
/// prevention applied to whole bytes) and the exact length in bits.
pub fn write_slice_header(
    p: &StreamParams,
    idr: bool,
    frame_num: u32,
    idr_pic_id: u32,
    qp_delta: i32,
) -> (Vec<u8>, usize) {
    let mut w = BitWriter::default();
    w.ue(0); // first_mb_in_slice
    w.ue(if idr { 7 } else { 5 }); // all slices I / P
    w.ue(0); // pic_parameter_set_id
    w.put(frame_num, p.log2_max_frame_num);
    if idr {
        w.ue(idr_pic_id);
    } else {
        w.flag(false); // num_ref_idx_active_override_flag
        w.flag(false); // ref_pic_list_modification_flag_l0
    }
    // dec_ref_pic_marking: IDR no_output_of_prior_pics + long_term_reference,
    // otherwise adaptive_ref_pic_marking_mode_flag.
    if idr {
        w.flag(false);
        w.flag(false);
    } else {
        w.flag(false);
    }
    if p.cabac && !idr {
        w.ue(0); // cabac_init_idc
    }
    w.se(qp_delta);
    w.ue(0); // disable_deblocking_filter_idc
    w.se(0);
    w.se(0);
    let bits = w.out.len() * 8 + w.used as usize;
    let mut whole = w.out;
    let partial = if w.used > 0 {
        Some(w.current << (8 - w.used))
    } else {
        None
    };
    let header = if idr { 0x65 } else { 0x41 };
    let mut out = vec![0, 0, 0, 1, header];
    let start = out.len();
    escape(&whole, &mut out);
    let added = out.len() - start - whole.len();
    whole.clear();
    out.extend(partial);
    (out, (5 + added) * 8 + bits)
}

/// NAL unit types present in an Annex B access unit.
pub fn nal_types(data: &[u8]) -> Vec<u8> {
    split_annexb(data)
        .iter()
        .map(|unit| unit[0] & 0x1f)
        .collect()
}

/// Smallest H.264 level that allows this frame size at this rate.
pub fn level_for(width_mbs: u32, height_mbs: u32, fps: u32) -> u8 {
    let frame = width_mbs * height_mbs;
    let rate = frame * fps.max(30);
    const LEVELS: [(u8, u32, u32); 9] = [
        (31, 3600, 108_000),
        (32, 5120, 216_000),
        (40, 8192, 245_760),
        (42, 8704, 522_240),
        (50, 22_080, 589_824),
        (51, 36_864, 983_040),
        (52, 36_864, 2_073_600),
        (60, 139_264, 4_177_920),
        (62, 139_264, 16_711_680),
    ];
    LEVELS
        .iter()
        .find(|(_, max_frame, max_rate)| frame <= *max_frame && rate <= *max_rate)
        .map(|level| level.0)
        .unwrap_or(62)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb_round_trip() {
        let mut w = BitWriter::default();
        for value in [0u32, 1, 2, 3, 7, 254, 65_535, 1_000_000] {
            w.ue(value);
        }
        for value in [0i32, 1, -1, 2, -2, 26, -26, 1000, -1000] {
            w.se(value);
        }
        w.put(0b101, 3);
        let data = w.finish();
        let mut r = BitReader::new(&data);
        for value in [0u32, 1, 2, 3, 7, 254, 65_535, 1_000_000] {
            assert_eq!(r.ue().unwrap(), value);
        }
        for value in [0i32, 1, -1, 2, -2, 26, -26, 1000, -1000] {
            assert_eq!(r.se().unwrap(), value);
        }
        assert_eq!(r.bits(3).unwrap(), 0b101);
        assert!(!r.more_rbsp_data());
    }

    #[test]
    fn emulation_prevention_round_trip() {
        let rbsp = [0u8, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 5, 0, 0];
        let mut escaped = Vec::new();
        escape(&rbsp, &mut escaped);
        assert_eq!(
            escaped,
            [0, 0, 3, 0, 0, 3, 0, 1, 0, 0, 3, 2, 0, 0, 3, 3, 5, 0, 0]
        );
        assert_eq!(unescape(&escaped, usize::MAX), rbsp);
    }

    #[test]
    fn annexb_split_handles_both_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4,
        ];
        let units = split_annexb(&stream);
        assert_eq!(units, vec![&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 4]]);
    }

    fn params(cabac: bool) -> StreamParams {
        StreamParams {
            profile_idc: if cabac { 100 } else { 66 },
            level_idc: 40,
            width_mbs: 86,
            height_mbs: 48,
            crop_right: 10,
            crop_bottom: 0,
            log2_max_frame_num: 8,
            cabac,
            pic_init_qp: 26,
        }
    }

    #[test]
    fn written_headers_parse_back() {
        for cabac in [false, true] {
            let p = params(cabac);
            let sps_nal = write_sps(&p);
            let sps = parse_sps(&unescape(&sps_nal[5..], usize::MAX)).unwrap();
            assert_eq!((sps.width(), sps.height()), (1366, 768));
            assert_eq!(sps.poc_type, 2);
            assert_eq!(sps.max_num_ref_frames, 1);
            assert_eq!(sps.log2_max_frame_num, 8);
            let pps_nal = write_pps(&p);
            let pps = parse_pps(&unescape(&pps_nal[5..], usize::MAX)).unwrap();
            assert_eq!(pps.entropy_coding_mode, cabac);
            assert!(pps.deblocking_filter_control_present);
            assert!(!pps.transform_8x8_mode);
        }
    }

    #[test]
    fn written_slice_header_parses_back() {
        let p = params(true);
        let sps = parse_sps(&unescape(&write_sps(&p)[5..], usize::MAX)).unwrap();
        let pps = parse_pps(&unescape(&write_pps(&p)[5..], usize::MAX)).unwrap();
        for (idr, frame_num, qp_delta) in [(true, 0, 0), (false, 7, -6), (false, 255, 12)] {
            let (mut bytes, bits) = write_slice_header(&p, idr, frame_num, 3, qp_delta);
            assert_eq!(bits, bytes.len() * 8 - (8 - bits % 8) % 8);
            bytes.extend_from_slice(&[0xff, 0xff]);
            let (h, _, _) =
                parse_slice_header(&bytes[4..], |_| Some(pps.clone()), |_| Some(sps.clone()))
                    .unwrap();
            assert_eq!(h.idr, idr);
            assert_eq!(h.frame_num, frame_num);
            assert_eq!(h.slice_qp_delta, qp_delta);
            assert_eq!(h.header_bits, bits - 32);
            if idr {
                assert_eq!(h.idr_pic_id, 3);
            }
        }
    }

    fn slice(frame_num: u32, idr: bool, mmco: Option<Vec<Mmco>>) -> SliceHeader {
        SliceHeader {
            nal_ref_idc: 3,
            idr,
            slice_type: if idr { 2 } else { 0 },
            frame_num,
            mmco,
            ..Default::default()
        }
    }

    fn sps(refs: u32) -> Sps {
        Sps {
            log2_max_frame_num: 4,
            poc_type: 2,
            max_num_ref_frames: refs,
            ..Default::default()
        }
    }

    #[test]
    fn sliding_window_and_wrap() {
        let sps = sps(2);
        let mut dpb = Dpb::default();
        for frame in 0..40u32 {
            let h = slice(frame % 16, frame == 0, None);
            let poc = dpb.poc(&h, &sps);
            assert_eq!(poc.0, 2 * frame as i32, "frame {frame}");
            if frame > 1 {
                let list = dpb.list0(&h, &sps).unwrap();
                assert_eq!(list[0].frame_num, (frame - 1) % 16);
            }
            dpb.finish(&h, &sps, frame as usize % 3, poc);
            assert!(dpb.refs.len() <= 2);
        }
    }

    #[test]
    fn list_modification_and_long_term() {
        let sps = sps(4);
        let mut dpb = Dpb::default();
        for frame in 0..4u32 {
            let h = slice(frame, frame == 0, None);
            let poc = dpb.poc(&h, &sps);
            dpb.finish(&h, &sps, frame as usize, poc);
        }
        // Default order: 3, 2, 1, 0. Move frame 1 to the front.
        let mut h = slice(4, false, None);
        h.num_ref_idx_l0_active_minus1 = 3;
        h.modifications = vec![(0, 2)];
        let list = dpb.list0(&h, &sps).unwrap();
        let order: Vec<u32> = list.iter().map(|p| p.frame_num).collect();
        assert_eq!(order, vec![1, 3, 2, 0]);
        // Drop frame 1, turn frame 0 into long-term index 0: it sorts last.
        let h = slice(4, false, Some(vec![(1, 2, 0), (3, 3, 0)]));
        let poc = dpb.poc(&h, &sps);
        dpb.finish(&h, &sps, 4, poc);
        let mut h = slice(5, false, None);
        h.num_ref_idx_l0_active_minus1 = 3;
        let list = dpb.list0(&h, &sps).unwrap();
        assert!(list.last().unwrap().long_term);
        assert_eq!(list.last().unwrap().slot, 0);
    }
}
