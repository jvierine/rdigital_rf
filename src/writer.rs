//! Digital RF 2.x HDF5 sample writer and Digital Metadata writer.
//!
//! The layout follows upstream DigitalRF 2.6: `drf_properties.h5`, hourly
//! (`subdir_cadence_secs`) directories and `rf@<seconds>.<ms>.h5` files holding
//! `rf_data` (rows x subchannels) and `rf_data_index` (global sample, row).
//! Files are written under a temporary name and published by rename when the
//! writer moves past their cadence or on [`Writer::close`]; dropping a writer
//! leaves only temporary files, never a truncated published file.
//!
//! Several writers may share one channel directory when they write disjoint
//! files (for example MPI ranks that own whole file-cadence intervals). The
//! properties file is created atomically and later writers verify it matches.
use crate::typed::Sample;
use crate::Scalar;
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use hdf5::types::{CompoundField, CompoundType, FixedAscii, TypeDescriptor, VarLenUnicode};
use hdf5::{Dataset, File, H5Type};
use std::fs;
use std::marker::PhantomData;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::str::FromStr;

const VERSION: &str = "2.6.0";
const EPOCH: &str = "1970-01-01T00:00:00Z";
const TIME_DESCRIPTION: &str = "All times in this format are in number of samples since the epoch in the epoch attribute.  The first sample time will be sample_rate * UTC time at first sample.  Attribute init_utc_timestamp records this init UTC time so that a conversion to any other time is possible given the number of leapseconds difference at init_utc_timestamp.  Leapseconds that occur during data recording are included in the data.";

/// Channel layout written to `drf_properties.h5` and to every `rf_data` dataset.
#[derive(Clone, Debug)]
pub struct WriterOptions {
    pub sample_rate_numerator: u64,
    pub sample_rate_denominator: u64,
    pub num_subchannels: usize,
    pub file_cadence_millisecs: u64,
    pub subdir_cadence_secs: u64,
    /// Upstream flag only; gaps are always indexed explicitly.
    pub is_continuous: bool,
    /// 0 disables compression; 1..=9 selects HDF5 deflate.
    pub compression_level: u8,
    /// Rows per HDF5 chunk; 0 selects min(samples per file, 65536).
    pub chunk_rows: usize,
    pub uuid: String,
}
impl Default for WriterOptions {
    fn default() -> Self {
        Self {
            sample_rate_numerator: 1,
            sample_rate_denominator: 1,
            num_subchannels: 1,
            file_cadence_millisecs: 1000,
            subdir_cadence_secs: 3600,
            is_continuous: false,
            compression_level: 0,
            chunk_rows: 0,
            uuid: String::new(),
        }
    }
}

fn u64_attr(h: &hdf5::Location, n: &str, v: u64) -> Result<()> {
    h.new_attr::<u64>().create(n)?.write_scalar(&v)?;
    Ok(())
}
fn i32_attr(h: &hdf5::Location, n: &str, v: i32) -> Result<()> {
    h.new_attr::<i32>().create(n)?.write_scalar(&v)?;
    Ok(())
}
/// Fixed-length ASCII with an exact null-terminated size, matching upstream.
fn text_attr(h: &hdf5::Location, n: &str, v: &str) -> Result<()> {
    ensure!(
        v.is_ascii() && v.len() < 512,
        "attribute {n} must be short ASCII"
    );
    let a = hdf5::AttributeBuilder::new(h)
        .empty_as(&TypeDescriptor::FixedAscii(v.len() + 1))
        .shape(())
        .create(n)?;
    a.write_scalar(&FixedAscii::<512>::from_ascii(v.as_bytes())?)?;
    Ok(())
}
fn read_u64(h: &File, n: &str) -> Result<u64> {
    let a = h.attr(n)?;
    Ok(match a.dtype()?.to_descriptor()? {
        TypeDescriptor::Integer(_) => {
            let v = a.read_scalar::<i64>()?;
            ensure!(v >= 0, "negative {n}");
            v as u64
        }
        _ => a.read_scalar::<u64>()?,
    })
}

fn mul_div_floor(a: u64, b: u64, c: u64) -> Result<u64> {
    let v = u128::from(a)
        .checked_mul(u128::from(b))
        .context("sample arithmetic overflow")?
        / u128::from(c);
    Ok(u64::try_from(v)?)
}
fn mul_div_ceil(a: u64, b: u64, c: u64) -> Result<u64> {
    let p = u128::from(a)
        .checked_mul(u128::from(b))
        .context("sample arithmetic overflow")?;
    Ok(u64::try_from(p.div_ceil(u128::from(c)))?)
}

struct OpenRf {
    tmp: PathBuf,
    path: PathBuf,
    ms: u64,
    end: u64,
    data: Dataset,
    index: Dataset,
    rows: usize,
    index_rows: usize,
    stop: u64,
    file: File,
}

/// Single-writer Digital RF channel writer for one sample type.
pub struct Writer<T: Sample> {
    path: PathBuf,
    options: WriterOptions,
    current: Option<OpenRf>,
    next: Option<u64>,
    sequence: i32,
    init_utc: u64,
    _t: PhantomData<T>,
}

fn component_attrs<T: Sample>() -> (u64, u64) {
    let class = if <T::Component as Scalar>::FLOAT {
        1
    } else {
        0
    };
    (class, size_of::<T::Component>() as u64)
}

impl<T: Sample> Writer<T> {
    /// Create (or join) a channel directory. Existing properties must match.
    pub fn create(channel: impl AsRef<Path>, options: WriterOptions) -> Result<Self> {
        let o = &options;
        ensure!(
            o.num_subchannels > 0
                && o.sample_rate_numerator > 0
                && o.sample_rate_denominator > 0
                && o.file_cadence_millisecs > 0
                && o.subdir_cadence_secs > 0
                && o.compression_level <= 9,
            "invalid Digital RF writer options"
        );
        ensure!(
            (o.subdir_cadence_secs * 1000) % o.file_cadence_millisecs == 0,
            "file cadence must divide subdirectory cadence"
        );
        ensure!(o.uuid.is_ascii(), "uuid must be ASCII");
        let path = channel.as_ref().to_path_buf();
        fs::create_dir_all(&path)?;
        let props = path.join("drf_properties.h5");
        let (class, size) = component_attrs::<T>();
        if !props.exists() {
            let temp = path.join(format!("drf_properties.h5.{}.partial", std::process::id()));
            {
                let h = File::create(&temp)?;
                Self::write_layout(&h, o, class, size)?;
                h.flush()?;
            }
            // Rename is atomic; concurrent creators publish identical layouts.
            fs::rename(&temp, &props)?;
        }
        let h = File::open(&props)?;
        for (n, v) in [
            ("sample_rate_numerator", o.sample_rate_numerator),
            ("sample_rate_denominator", o.sample_rate_denominator),
            ("num_subchannels", o.num_subchannels as u64),
            ("is_complex", T::COMPLEX as u64),
            ("H5Tget_class", class),
            ("H5Tget_size", size),
            ("file_cadence_millisecs", o.file_cadence_millisecs),
            ("subdir_cadence_secs", o.subdir_cadence_secs),
        ] {
            ensure!(
                read_u64(&h, n)? == v,
                "existing drf_properties.h5 differs in {n}"
            );
        }
        let init_utc = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        Ok(Self {
            path,
            options,
            current: None,
            next: None,
            sequence: 0,
            init_utc,
            _t: PhantomData,
        })
    }
    fn write_layout(h: &hdf5::Location, o: &WriterOptions, class: u64, size: u64) -> Result<()> {
        u64_attr(h, "H5Tget_class", class)?;
        u64_attr(h, "H5Tget_size", size)?;
        u64_attr(h, "H5Tget_order", 0)?;
        u64_attr(h, "H5Tget_precision", size * 8)?;
        u64_attr(h, "H5Tget_offset", 0)?;
        u64_attr(h, "subdir_cadence_secs", o.subdir_cadence_secs)?;
        u64_attr(h, "file_cadence_millisecs", o.file_cadence_millisecs)?;
        u64_attr(h, "sample_rate_numerator", o.sample_rate_numerator)?;
        u64_attr(h, "sample_rate_denominator", o.sample_rate_denominator)?;
        i32_attr(h, "is_complex", T::COMPLEX as i32)?;
        i32_attr(h, "num_subchannels", i32::try_from(o.num_subchannels)?)?;
        i32_attr(h, "is_continuous", o.is_continuous as i32)?;
        text_attr(h, "epoch", EPOCH)?;
        text_attr(h, "digital_rf_time_description", TIME_DESCRIPTION)?;
        text_attr(h, "digital_rf_version", VERSION)?;
        Ok(())
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Next sample index this writer accepts (writes must not go backwards).
    pub fn next_sample(&self) -> Option<u64> {
        self.next
    }
    fn file_ms(&self, sample: u64) -> Result<u64> {
        let o = &self.options;
        let ms = mul_div_floor(
            sample,
            o.sample_rate_denominator * 1000,
            o.sample_rate_numerator,
        )?;
        Ok(ms / o.file_cadence_millisecs * o.file_cadence_millisecs)
    }
    /// First sample at or after the start of the cadence beginning at `ms`.
    fn first_sample(&self, ms: u64) -> Result<u64> {
        let o = &self.options;
        mul_div_ceil(
            ms,
            o.sample_rate_numerator,
            o.sample_rate_denominator * 1000,
        )
    }
    fn file_paths(&self, ms: u64) -> Result<(PathBuf, PathBuf)> {
        let second = ms / 1000;
        let directory =
            second / self.options.subdir_cadence_secs * self.options.subdir_cadence_secs;
        let date = DateTime::<Utc>::from_timestamp(i64::try_from(directory)?, 0)
            .context("timestamp outside calendar range")?;
        let dir = self.path.join(date.format("%Y-%m-%dT%H-%M-%S").to_string());
        let name = format!("rf@{}.{:03}.h5", second, ms % 1000);
        Ok((dir.join(format!("tmp.{name}")), dir.join(name)))
    }
    fn open(&mut self, ms: u64) -> Result<()> {
        let (tmp, path) = self.file_paths(ms)?;
        ensure!(
            !path.exists(),
            "refusing to overwrite published Digital RF file {}",
            path.display()
        );
        fs::create_dir_all(tmp.parent().unwrap())?;
        if tmp.exists() {
            fs::remove_file(&tmp)?; // stale partial file from an interrupted writer
        }
        let o = self.options.clone();
        let end = self.first_sample(ms + o.file_cadence_millisecs)?;
        let per_file = usize::try_from(end - self.first_sample(ms)?)?.max(1);
        let chunk = if o.chunk_rows == 0 {
            per_file.min(65536)
        } else {
            o.chunk_rows
        };
        let file = File::create_excl(&tmp)?;
        let mut builder = file
            .new_dataset::<T::Memory>()
            .shape((0.., o.num_subchannels))
            .chunk((chunk, o.num_subchannels));
        if o.compression_level > 0 {
            builder = builder.deflate(o.compression_level);
        }
        let data = builder.create("rf_data")?;
        let (class, size) = component_attrs::<T>();
        Self::write_layout(&data, &o, class, size)?;
        i32_attr(&data, "sequence_num", self.sequence)?;
        u64_attr(&data, "init_utc_timestamp", self.init_utc)?;
        u64_attr(
            &data,
            "computer_time",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
        )?;
        text_attr(&data, "uuid_str", &o.uuid)?;
        let index = file
            .new_dataset::<u64>()
            .shape((0.., 2))
            .chunk((64, 2))
            .create("rf_data_index")?;
        self.sequence += 1;
        self.current = Some(OpenRf {
            tmp,
            path,
            ms,
            end,
            data,
            index,
            rows: 0,
            index_rows: 0,
            stop: 0,
            file,
        });
        Ok(())
    }
    fn finish(&mut self) -> Result<()> {
        if let Some(c) = self.current.take() {
            c.file.flush()?;
            let OpenRf {
                tmp,
                path,
                file,
                data,
                index,
                rows,
                ..
            } = c;
            drop((data, index, file));
            if rows == 0 {
                fs::remove_file(&tmp)?;
            } else {
                ensure!(
                    !path.exists(),
                    "published file appeared: {}",
                    path.display()
                );
                fs::rename(&tmp, &path)?;
            }
        }
        Ok(())
    }
    /// Write `samples` (sample-major, `num_subchannels` values per row) starting at
    /// absolute index `start`. A start beyond the previous stop records a gap.
    pub fn write(&mut self, start: u64, samples: &[T]) -> Result<()> {
        let ns = self.options.num_subchannels;
        ensure!(
            samples.len() % ns == 0,
            "sample count must be a multiple of num_subchannels"
        );
        if let Some(next) = self.next {
            ensure!(start >= next, "overlapping or backward Digital RF write");
        }
        let total = (samples.len() / ns) as u64;
        let mut done = 0u64;
        while done < total {
            let s = start + done;
            let ms = self.file_ms(s)?;
            if self.current.as_ref().map(|c| c.ms) != Some(ms) {
                self.finish()?;
                self.open(ms)?;
            }
            let c = self.current.as_mut().unwrap();
            let n = (total - done).min(c.end - s);
            if c.rows == 0 || s != c.stop {
                c.index.resize((c.index_rows + 1, 2))?;
                c.index.write_slice(
                    &ndarray_row(&[s, c.rows as u64]),
                    (c.index_rows..c.index_rows + 1, ..),
                )?;
                c.index_rows += 1;
            }
            let rows = usize::try_from(n)?;
            let a = usize::try_from(done)? * ns;
            let mem: Vec<T::Memory> = samples[a..a + rows * ns]
                .iter()
                .map(|v| v.into_memory())
                .collect();
            c.data.resize((c.rows + rows, ns))?;
            let arr = ndarray::ArrayView2::from_shape((rows, ns), &mem)?;
            c.data.write_slice(arr, (c.rows..c.rows + rows, ..))?;
            c.rows += rows;
            c.stop = s + n;
            done += n;
        }
        self.next = Some(start + total);
        Ok(())
    }
    /// Publish the open file. Further writes may continue afterwards.
    pub fn flush(&mut self) -> Result<()> {
        self.finish()
    }
    pub fn close(mut self) -> Result<()> {
        self.finish()
    }
}

fn ndarray_row(v: &[u64; 2]) -> ndarray::Array2<u64> {
    ndarray::Array2::from_shape_vec((1, 2), v.to_vec()).unwrap()
}

/// One Digital Metadata field value. Arrays are one-dimensional.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    I64(i64),
    U64(u64),
    I32(i32),
    F64(f64),
    F32(f32),
    Text(String),
    I64s(Vec<i64>),
    U64s(Vec<u64>),
    I32s(Vec<i32>),
    U8s(Vec<u8>),
    F64s(Vec<f64>),
    F32s(Vec<f32>),
}

/// Digital Metadata channel layout (`dmd_properties.h5`).
#[derive(Clone, Debug)]
pub struct MetadataOptions {
    pub sample_rate_numerator: u64,
    pub sample_rate_denominator: u64,
    pub subdir_cadence_secs: u64,
    pub file_cadence_secs: u64,
    pub file_name: String,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Column {
    column: FixedAscii<128>,
}
unsafe impl H5Type for Column {
    fn type_descriptor() -> TypeDescriptor {
        TypeDescriptor::Compound(CompoundType {
            fields: vec![CompoundField::typed::<FixedAscii<128>>("column", 0, 0)],
            size: size_of::<Self>(),
        })
    }
}

struct OpenMeta {
    file_index: u64,
    tmp: PathBuf,
    path: PathBuf,
    file: File,
}

/// Single-writer Digital Metadata channel writer. Field names are fixed at
/// creation so independent writers can share one properties file.
pub struct MetadataWriter {
    path: PathBuf,
    options: MetadataOptions,
    fields: Vec<String>,
    current: Option<OpenMeta>,
    last: Option<u64>,
}

impl MetadataWriter {
    pub fn create(
        directory: impl AsRef<Path>,
        options: MetadataOptions,
        fields: &[&str],
    ) -> Result<Self> {
        let o = &options;
        ensure!(
            o.sample_rate_numerator > 0
                && o.sample_rate_denominator > 0
                && o.file_cadence_secs > 0
                && o.subdir_cadence_secs > 0
                && o.subdir_cadence_secs % o.file_cadence_secs == 0,
            "invalid Digital Metadata options"
        );
        ensure!(
            !o.file_name.is_empty() && !o.file_name.contains(['/', '@']),
            "invalid metadata file name"
        );
        let mut names: Vec<String> = fields.iter().map(|s| s.to_string()).collect();
        names.sort();
        names.dedup();
        ensure!(
            names.len() == fields.len() && names.iter().all(|n| n.len() < 128 && n.is_ascii()),
            "fields must be unique ASCII names shorter than 128 bytes"
        );
        let path = directory.as_ref().to_path_buf();
        fs::create_dir_all(&path)?;
        let props = path.join("dmd_properties.h5");
        if !props.exists() {
            let temp = path.join(format!("dmd_properties.h5.{}.partial", std::process::id()));
            {
                let h = File::create(&temp)?;
                for (n, v) in [
                    ("subdir_cadence_secs", o.subdir_cadence_secs),
                    ("file_cadence_secs", o.file_cadence_secs),
                    ("sample_rate_numerator", o.sample_rate_numerator),
                    ("sample_rate_denominator", o.sample_rate_denominator),
                ] {
                    h.new_attr::<i64>()
                        .create(n)?
                        .write_scalar(&i64::try_from(v)?)?;
                }
                text_attr(&h, "file_name", &o.file_name)?;
                text_attr(&h, "digital_metadata_version", "2.5")?;
                let cols = names
                    .iter()
                    .map(|n| {
                        Ok(Column {
                            column: FixedAscii::from_ascii(n.as_bytes())?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                h.new_dataset_builder().with_data(&cols).create("fields")?;
                h.flush()?;
            }
            fs::rename(&temp, &props)?;
        }
        let h = File::open(&props)?;
        for (n, v) in [
            ("subdir_cadence_secs", o.subdir_cadence_secs),
            ("file_cadence_secs", o.file_cadence_secs),
            ("sample_rate_numerator", o.sample_rate_numerator),
            ("sample_rate_denominator", o.sample_rate_denominator),
        ] {
            ensure!(
                read_u64(&h, n)? == v,
                "existing dmd_properties.h5 differs in {n}"
            );
        }
        let stored: Vec<String> = h
            .dataset("fields")?
            .read_raw::<Column>()?
            .iter()
            .map(|c| c.column.as_str().to_owned())
            .collect();
        ensure!(
            stored == names,
            "existing dmd_properties.h5 has different fields"
        );
        Ok(Self {
            path,
            options,
            fields: names,
            current: None,
            last: None,
        })
    }
    fn finish(&mut self) -> Result<()> {
        if let Some(c) = self.current.take() {
            c.file.flush()?;
            drop(c.file);
            ensure!(
                !c.path.exists(),
                "published file appeared: {}",
                c.path.display()
            );
            fs::rename(&c.tmp, &c.path)?;
        }
        Ok(())
    }
    /// Write one record at absolute sample index `sample`. Every configured
    /// field must be present exactly once; samples must increase.
    pub fn write(&mut self, sample: u64, values: &[(&str, Value)]) -> Result<()> {
        if let Some(last) = self.last {
            ensure!(sample > last, "metadata samples must increase");
        }
        let mut keys: Vec<&str> = values.iter().map(|(k, _)| *k).collect();
        keys.sort();
        ensure!(
            keys.len() == self.fields.len() && keys.iter().zip(&self.fields).all(|(a, b)| a == b),
            "metadata record fields differ from configured fields"
        );
        let o = self.options.clone();
        let per_file = u128::from(o.file_cadence_secs) * u128::from(o.sample_rate_numerator);
        // Upstream: file index = floor(sample / (cadence * samples_per_second)).
        let file_index =
            u64::try_from(u128::from(sample) * u128::from(o.sample_rate_denominator) / per_file)?;
        if self.current.as_ref().map(|c| c.file_index) != Some(file_index) {
            self.finish()?;
            let ts = file_index * o.file_cadence_secs;
            let sub = ts / o.subdir_cadence_secs * o.subdir_cadence_secs;
            let date = DateTime::<Utc>::from_timestamp(i64::try_from(sub)?, 0)
                .context("timestamp outside calendar range")?;
            let dir = self.path.join(date.format("%Y-%m-%dT%H-%M-%S").to_string());
            fs::create_dir_all(&dir)?;
            let name = format!("{}@{}.h5", o.file_name, ts);
            let path = dir.join(&name);
            ensure!(
                !path.exists(),
                "refusing to overwrite published metadata file {}",
                path.display()
            );
            let tmp = dir.join(format!("tmp.{name}"));
            if tmp.exists() {
                fs::remove_file(&tmp)?;
            }
            let file = File::create_excl(&tmp)?;
            self.current = Some(OpenMeta {
                file_index,
                tmp,
                path,
                file,
            });
        }
        let g = self
            .current
            .as_ref()
            .unwrap()
            .file
            .create_group(&sample.to_string())?;
        for (k, v) in values {
            match v {
                Value::I64(x) => g
                    .new_dataset_builder()
                    .with_data(&ndarray::arr0(*x))
                    .create(*k)?,
                Value::U64(x) => g
                    .new_dataset_builder()
                    .with_data(&ndarray::arr0(*x))
                    .create(*k)?,
                Value::I32(x) => g
                    .new_dataset_builder()
                    .with_data(&ndarray::arr0(*x))
                    .create(*k)?,
                Value::F64(x) => g
                    .new_dataset_builder()
                    .with_data(&ndarray::arr0(*x))
                    .create(*k)?,
                Value::F32(x) => g
                    .new_dataset_builder()
                    .with_data(&ndarray::arr0(*x))
                    .create(*k)?,
                Value::Text(s) => g
                    .new_dataset_builder()
                    .with_data(&ndarray::arr0(VarLenUnicode::from_str(s)?))
                    .create(*k)?,
                Value::I64s(x) => g.new_dataset_builder().with_data(x.as_slice()).create(*k)?,
                Value::U64s(x) => g.new_dataset_builder().with_data(x.as_slice()).create(*k)?,
                Value::I32s(x) => g.new_dataset_builder().with_data(x.as_slice()).create(*k)?,
                Value::U8s(x) => g.new_dataset_builder().with_data(x.as_slice()).create(*k)?,
                Value::F64s(x) => g.new_dataset_builder().with_data(x.as_slice()).create(*k)?,
                Value::F32s(x) => g.new_dataset_builder().with_data(x.as_slice()).create(*k)?,
            };
        }
        self.last = Some(sample);
        Ok(())
    }
    pub fn flush(&mut self) -> Result<()> {
        self.finish()
    }
    pub fn close(mut self) -> Result<()> {
        self.finish()
    }
}
