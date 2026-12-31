use nv_rs_core::gpu::pmu_clk_vf_status::{
    ClkVfStatus, CLK_VF_POINT_STATUS_OFFSET, MIN_READ_BYTES, RM_WINDOW_BYTES,
};
use nv_rs_core::gpu::pmu_surface_size::GV100_SUPER_SURFACE_BYTES;
use std::io::{self, Read};

fn main() -> Result<(), &'static str> {
    let mut surface = Vec::new();
    io::stdin()
        .read_to_end(&mut surface)
        .map_err(|_| "could not read the saved surface")?;
    if surface.len() as u64 != GV100_SUPER_SURFACE_BYTES {
        return Err("unexpected GV100 super-surface size");
    }
    let window = &surface[CLK_VF_POINT_STATUS_OFFSET..][..RM_WINDOW_BYTES];
    let full = ClkVfStatus::parse(window).ok_or("invalid VF status")?;
    let trimmed =
        ClkVfStatus::parse(&window[..MIN_READ_BYTES]).ok_or("invalid trimmed VF status")?;
    if !full.gpc_points().eq(trimmed.gpc_points())
        || full.mclk_point() != trimmed.mclk_point()
        || full.disp_points() != trimmed.disp_points()
    {
        return Err("trimmed VF status differs from full status");
    }
    println!(
        "{{\"gpc_points\":{},\"mclk_mhz\":{},\"mclk_logic_vmin_uv\":{},\"display_points\":{}}}",
        full.gpc_points().count(),
        full.mclk_point().freq_mhz,
        full.mclk_logic_vmin_uv(),
        full.disp_points().len(),
    );
    Ok(())
}
