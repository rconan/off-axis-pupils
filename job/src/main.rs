//! GMT off-axis exit-pupil masks
//!
//! Ray traces sources on-axis and at the given zenith angles along the x and/or y axes
//! through the GMT (M1 + M2) and writes, for each field:
//!  - `pupil_on-axis.png`, `pupil_<axis>_<zenith>arcmin.png`: binary masks (white: lit),
//!    `n_px x n_px` over 25.5m, +x to the right and +y up,
//!  - `montage.png`: one row per axis, on-axis first, with the pupil area lost
//!    compared to on-axis in red,
//!  - `manifest.json`: sampling and the collecting area of each field.
//!
//! The output is a local directory or `s3://<bucket>/<prefix>`.
//!
//! The M1 and M2 mode files are read from `--modes-dir`, or downloaded from `--modes-url`
//! (`s3://<bucket>/<prefix>`) when the directory doesn't have them.
//! Only the mirror outlines are used, no mode is applied.
//!
//! The truss shadow on the center segment is always its on-axis projection.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, bail};
use clap::Parser;
use crseo::{Builder, FromBuilder, Gmt, Source};
use futures::StreamExt;
use image::{GrayImage, Luma, Rgb, RgbImage};
use object_store::{
    ObjectStore, ObjectStoreExt, PutPayload, aws::AmazonS3Builder, local::LocalFileSystem,
    path::Path as ObjectPath,
};
use serde::Serialize;
use tokio::io::AsyncWriteExt;

const PUPIL_SIZE: f64 = 25.5;
const MAX_ZENITH_ARCMIN: f32 = 15.;
const N_PX_RANGE: std::ops::RangeInclusive<usize> = 64..=2049;
const M1_MODES: &str = "bending modes";
const M2_MODES: &str = "Karhunen-Loeve";

#[derive(Parser, Debug)]
#[command(about = "GMT off-axis exit-pupil masks")]
struct Args {
    /// Zenith angles [arcmin], 0 is on-axis
    #[arg(long, value_delimiter = ',', default_value = "0,6,8,10")]
    fields: Vec<f32>,
    /// Axes the off-axis sources are along: x (azimuth 0deg) and/or y (azimuth 90deg)
    #[arg(long, value_delimiter = ',', default_value = "x,y")]
    axes: Vec<String>,
    /// Pupil sampling [pixel]
    #[arg(long, default_value_t = 1001)]
    n_px: usize,
    /// Output: a local directory or s3://<bucket>/<prefix>
    #[arg(long)]
    output: String,
    /// Directory with the mirror mode files
    #[arg(long, env = "GMT_MODES_PATH", default_value = "/tmp/gmtMirrors")]
    modes_dir: PathBuf,
    /// Where to download the mirror mode files from if missing: s3://<bucket>/<prefix>
    #[arg(long, env = "MODES_URL")]
    modes_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct Field {
    name: String,
    axis: Option<char>,
    zenith_arcmin: f32,
    azimuth_deg: f32,
    area_m2: f64,
    file: String,
}

#[derive(Serialize)]
struct Manifest {
    n_px: usize,
    pupil_size_m: f64,
    pixel_scale_m: f64,
    orientation: &'static str,
    note: &'static str,
    fields: Vec<Field>,
    montage: &'static str,
}

/// Splits `s3://bucket/prefix` into an object store and a prefix,
/// anything else is a local directory
fn store(url: &str) -> anyhow::Result<(Arc<dyn ObjectStore>, ObjectPath)> {
    if let Some(rest) = url.strip_prefix("s3://") {
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        let s3 = AmazonS3Builder::from_env().with_bucket_name(bucket).build()?;
        Ok((Arc::new(s3), ObjectPath::from(prefix)))
    } else {
        std::fs::create_dir_all(url)?;
        Ok((
            Arc::new(LocalFileSystem::new_with_prefix(url)?),
            ObjectPath::default(),
        ))
    }
}

/// Downloads the mirror mode files that are missing in `dir`
async fn fetch_modes(dir: &Path, url: Option<&str>) -> anyhow::Result<()> {
    for name in [M1_MODES, M2_MODES] {
        let file = dir.join(name).with_extension("ceo");
        if file.is_file() {
            continue;
        }
        let Some(url) = url else {
            bail!(
                "{} is missing and no --modes-url to download it from",
                file.display()
            );
        };
        let (s3, prefix) = store(url)?;
        let key = prefix.clone().join(format!("{name}.ceo").as_str());
        eprintln!("downloading {url}/{name}.ceo");
        tokio::fs::create_dir_all(dir).await?;
        let partial = file.with_extension("ceo.partial");
        let mut out = tokio::fs::File::create(&partial).await?;
        let mut stream = s3.get(&key).await?.into_stream();
        while let Some(chunk) = stream.next().await {
            out.write_all(&chunk?).await?;
        }
        out.flush().await?;
        tokio::fs::rename(&partial, &file).await?;
    }
    Ok(())
}

/// The sources: on-axis first, then each zenith angle along each axis
fn fields(args: &Args) -> anyhow::Result<Vec<(Option<char>, f32, f32)>> {
    if !N_PX_RANGE.contains(&args.n_px) {
        bail!("--n-px must be in {N_PX_RANGE:?}, found {}", args.n_px);
    }
    let mut zeniths = args.fields.clone();
    if let Some(z) = zeniths
        .iter()
        .find(|z| !z.is_finite() || **z < 0. || **z > MAX_ZENITH_ARCMIN)
    {
        bail!("the fields must be in [0,{MAX_ZENITH_ARCMIN}]arcmin, found {z}");
    }
    zeniths.sort_by(f32::total_cmp);
    zeniths.dedup();
    let mut axes: Vec<char> = Vec::new();
    for a in &args.axes {
        match a.trim() {
            "x" => axes.push('x'),
            "y" => axes.push('y'),
            other => bail!("the axes must be x and/or y, found {other:?}"),
        }
    }
    axes.sort();
    axes.dedup();
    if axes.is_empty() {
        bail!("at least one of the x or y axes is required");
    }
    let mut fields = vec![(None, 0f32, 0f32)];
    for &axis in &axes {
        let azimuth = if axis == 'x' { 0. } else { 90. };
        fields.extend(
            zeniths
                .iter()
                .filter(|z| **z > 0.)
                .map(|&z| (Some(axis), z, azimuth)),
        );
    }
    Ok(fields)
}

fn name(axis: Option<char>, zenith: f32) -> String {
    match axis {
        None => "pupil_on-axis".into(),
        Some(a) if zenith.fract() == 0. => format!("pupil_{a}_{zenith:02.0}arcmin"),
        Some(a) => format!("pupil_{a}_{zenith:05.2}arcmin"),
    }
}

/// Row-major mask, x the fast index, to an image with +y up
fn to_image(mask: &[bool], n: usize) -> GrayImage {
    GrayImage::from_fn(n as u32, n as u32, |c, r| {
        Luma([if mask[(n - 1 - r as usize) * n + c as usize] { 255 } else { 0 }])
    })
}

fn montage(masks: &[(Option<char>, Vec<bool>)], n: usize) -> RgbImage {
    let step = n.div_ceil(400);
    let tile = n.div_ceil(step);
    let gap = 8;
    let on_axis = &masks[0].1;
    let rows: Vec<char> = {
        let mut r: Vec<char> = masks.iter().filter_map(|(a, _)| *a).collect();
        r.dedup();
        if r.is_empty() { vec!['x'] } else { r }
    };
    let row = |a: char| -> Vec<&Vec<bool>> {
        std::iter::once(on_axis)
            .chain(masks.iter().filter(|(b, _)| *b == Some(a)).map(|(_, m)| m))
            .collect()
    };
    let n_col = rows.iter().map(|&a| row(a).len()).max().unwrap_or(1);
    let (w, h) = (
        (n_col * (tile + gap) + gap) as u32,
        (rows.len() * (tile + gap) + gap) as u32,
    );
    let mut img = RgbImage::from_pixel(w, h, Rgb([64, 64, 64]));
    for (i, &a) in rows.iter().enumerate() {
        for (j, m) in row(a).into_iter().enumerate() {
            let (x0, y0) = (gap + j * (tile + gap), gap + i * (tile + gap));
            for r in 0..tile {
                for c in 0..tile {
                    let k = (n - 1 - (r * step).min(n - 1)) * n + (c * step).min(n - 1);
                    let px = match (m[k], on_axis[k]) {
                        (true, _) => Rgb([255, 255, 255]),
                        (false, true) => Rgb([217, 51, 51]),
                        (false, false) => Rgb([0, 0, 0]),
                    };
                    img.put_pixel((x0 + c) as u32, (y0 + r) as u32, px);
                }
            }
        }
    }
    img
}

fn png(img: impl Into<image::DynamicImage>) -> anyhow::Result<Vec<u8>> {
    let mut buf = std::io::Cursor::new(Vec::new());
    img.into().write_to(&mut buf, image::ImageFormat::Png)?;
    Ok(buf.into_inner())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let fields = fields(&args)?;
    let (out, prefix) = store(&args.output)?;
    fetch_modes(&args.modes_dir, args.modes_url.as_deref())
        .await
        .context("failed to get the mirror mode files")?;

    let n = args.n_px;
    let modes = |name: &str| args.modes_dir.join(name).to_string_lossy().into_owned();
    let mut gmt = Gmt::builder()
        .m1(modes(M1_MODES).as_str(), 0)
        .m2(&modes(M2_MODES), 0)
        .build()?;
    let mut src = Source::builder()
        .size(fields.len())
        .zenith_azimuth(
            fields.iter().map(|(_, z, _)| z.to_radians() / 60.).collect(),
            fields.iter().map(|(_, _, a)| a.to_radians()).collect(),
        )
        .pupil_size(PUPIL_SIZE)
        .pupil_sampling(n)
        .build()?;
    src.through(&mut gmt).xpupil();
    let amplitude = src.amplitude();

    let pixel_scale = PUPIL_SIZE / (n - 1) as f64;
    let mut manifest = Manifest {
        n_px: n,
        pupil_size_m: PUPIL_SIZE,
        pixel_scale_m: pixel_scale,
        orientation: "row-major images, +x to the right, +y up",
        note: "the truss shadow on the center segment is always its on-axis projection",
        fields: vec![],
        montage: "montage.png",
    };
    let mut masks = vec![];
    for (&(axis, zenith, azimuth), a) in fields.iter().zip(amplitude.chunks(n * n)) {
        let mask: Vec<bool> = a.iter().map(|x| *x > 0.5).collect();
        let name = name(axis, zenith);
        let file = format!("{name}.png");
        out.put(&prefix.clone().join(file.as_str()), PutPayload::from(png(to_image(&mask, n))?))
            .await?;
        let area = mask.iter().filter(|x| **x).count() as f64 * pixel_scale * pixel_scale;
        eprintln!("{name}: {area:.2}m^2");
        manifest.fields.push(Field {
            name,
            axis,
            zenith_arcmin: zenith,
            azimuth_deg: azimuth,
            area_m2: area,
            file,
        });
        masks.push((axis, mask));
    }
    out.put(&prefix.clone().join("montage.png"), PutPayload::from(png(montage(&masks, n))?))
        .await?;
    // the manifest last: its presence means the job completed
    out.put(
        &prefix.clone().join("manifest.json"),
        PutPayload::from(serde_json::to_vec_pretty(&manifest)?),
    )
    .await?;
    eprintln!("written to {}", args.output);
    Ok(())
}
