//! Writer round trips through this crate's reader and, when
//! RDIGITAL_RF_PYTHON names an interpreter with digital_rf==2.6.14, through
//! the upstream Python reader (tests/check_writer.py).
use rdigital_rf::{MetadataOptions, MetadataWriter, Reader, Value, Writer, WriterOptions, C64};
use std::path::Path;

/// Deterministic value at absolute sample `k`, exactly representable in f32.
fn value(k: u64) -> C64 {
    C64::new((k % 4096) as f32 * 0.5, -((k % 1000) as f32) - 0.25)
}

fn options(num: u64, den: u64) -> WriterOptions {
    WriterOptions {
        sample_rate_numerator: num,
        sample_rate_denominator: den,
        file_cadence_millisecs: 1000,
        subdir_cadence_secs: 3600,
        uuid: "writer-test".into(),
        ..Default::default()
    }
}

/// Blocks chosen to cross file and hour boundaries and to leave gaps.
const BLOCKS: [(u64, u64); 4] = [
    (3599 * 100 + 40, 150), // crosses 3600 s file and subdirectory boundary
    (3600 * 100 + 300, 7),  // gap, then a short block
    (3600 * 100 + 307, 93), // contiguous with the previous block: no new index row
    (3600 * 100 + 950, 5),
];

fn write_fixture(channel: &Path) {
    let mut w = Writer::<C64>::create(channel, options(100, 1)).unwrap();
    for &(start, n) in &BLOCKS {
        let v: Vec<C64> = (start..start + n).map(value).collect();
        w.write(start, &v).unwrap();
    }
    w.close().unwrap();
}

fn write_metadata(dir: &Path) {
    let mut m = MetadataWriter::create(
        dir,
        MetadataOptions {
            sample_rate_numerator: 100,
            sample_rate_denominator: 1,
            subdir_cadence_secs: 3600,
            file_cadence_secs: 60,
            file_name: "pulse".into(),
        },
        &["count", "gain", "header", "label", "taps"],
    )
    .unwrap();
    for (i, &(start, n)) in BLOCKS.iter().enumerate() {
        m.write(
            start,
            &[
                ("count", Value::I64(n as i64)),
                ("gain", Value::F64(0.5 * i as f64)),
                ("header", Value::U8s(vec![i as u8, 0xaa, 0x55])),
                ("label", Value::Text(format!("block {i}"))),
                ("taps", Value::F32s(vec![0.25, -1.5, i as f32])),
            ],
        )
        .unwrap();
    }
    m.close().unwrap();
}

#[test]
fn complex64_round_trip_with_gaps_and_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let ch = dir.path().join("ion");
    write_fixture(&ch);
    assert!(ch.join("1970-01-01T00-00-00/rf@3599.000.h5").is_file());
    assert!(ch.join("1970-01-01T01-00-00/rf@3600.000.h5").is_file());
    let mut r = Reader::open([dir.path()]).unwrap();
    assert_eq!(r.channels(), vec!["ion"]);
    let p = r.properties("ion").unwrap();
    assert!(p.is_complex && p.num_subchannels == 1);
    assert_eq!(
        r.bounds("ion").unwrap(),
        Some((BLOCKS[0].0, BLOCKS[3].0 + BLOCKS[3].1 - 1)) // inclusive
    );
    let lo = BLOCKS[0].0;
    let hi = BLOCKS[3].0 + BLOCKS[3].1;
    let got = r.read_as::<C64>("ion", lo..hi, 0).unwrap();
    let mut expected = Vec::new();
    for &(s, n) in &BLOCKS {
        expected.extend(s..s + n);
    }
    let mut seen = Vec::new();
    for b in &got.blocks {
        for (j, v) in b.data.iter().enumerate() {
            let k = b.start + j as u64;
            assert_eq!(*v, value(k), "sample {k}");
            seen.push(k);
        }
    }
    assert_eq!(seen, expected);
    let gaps = got.gaps.clone();
    assert_eq!(
        gaps,
        vec![
            (lo + 150)..(3600 * 100 + 300),
            (3600 * 100 + 400)..(3600 * 100 + 950)
        ]
    );
}

#[test]
fn rational_rate_file_boundaries_are_exact() {
    // 1000/3 Hz: file boundaries fall on ceil(ms * rate / 1000).
    let dir = tempfile::tempdir().unwrap();
    let ch = dir.path().join("r");
    let mut w = Writer::<C64>::create(&ch, options(1000, 3)).unwrap();
    let start = 333 * 10 - 5;
    let v: Vec<C64> = (start..start + 700).map(value).collect();
    w.write(start, &v).unwrap();
    w.close().unwrap();
    let mut r = Reader::open([&ch]).unwrap();
    let got = r
        .read_as::<C64>("r", start..start + 700, 0)
        .unwrap()
        .into_contiguous()
        .unwrap();
    assert_eq!(got, v);
    let f = hdf5::File::open(ch.join("1970-01-01T00-00-00/rf@10.000.h5")).unwrap();
    let idx = f
        .dataset("rf_data_index")
        .unwrap()
        .read_raw::<u64>()
        .unwrap();
    assert_eq!(idx, vec![3334, 0]); // ceil(10 s * 1000/3)
}

#[test]
fn shared_channel_disjoint_writers_and_safety_checks() {
    let dir = tempfile::tempdir().unwrap();
    let ch = dir.path().join("c");
    let mut a = Writer::<C64>::create(&ch, options(100, 1)).unwrap();
    let mut b = Writer::<C64>::create(&ch, options(100, 1)).unwrap();
    a.write(100, &[value(100); 10]).unwrap();
    b.write(500, &[value(500); 10]).unwrap();
    assert!(
        a.write(105, &[value(0)]).is_err(),
        "backward write accepted"
    );
    a.close().unwrap();
    b.close().unwrap();
    // Different layout on the same channel is refused.
    assert!(Writer::<C64>::create(&ch, options(200, 1)).is_err());
    assert!(Writer::<f32>::create(&ch, options(100, 1)).is_err());
    // Published files are never overwritten.
    let mut c = Writer::<C64>::create(&ch, options(100, 1)).unwrap();
    assert!(c.write(150, &[value(150)]).is_err());
    // A dropped writer publishes nothing.
    {
        let mut d = Writer::<C64>::create(&ch, options(100, 1)).unwrap();
        d.write(900, &[value(900); 4]).unwrap();
    }
    assert!(!ch.join("1970-01-01T00-00-00/rf@9.000.h5").exists());
    let mut r = Reader::open([&ch]).unwrap();
    assert_eq!(r.bounds("c").unwrap(), Some((100, 509)));
}

#[test]
fn metadata_records_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let m = dir.path().join("meta");
    write_metadata(&m);
    let f = hdf5::File::open(m.join("1970-01-01T00-00-00/pulse@3540.h5")).unwrap();
    let g = f.group(&BLOCKS[0].0.to_string()).unwrap();
    assert_eq!(
        g.dataset("count").unwrap().read_scalar::<i64>().unwrap(),
        150
    );
    assert_eq!(
        g.dataset("taps").unwrap().read_raw::<f32>().unwrap(),
        vec![0.25, -1.5, 0.]
    );
    let f = hdf5::File::open(m.join("1970-01-01T01-00-00/pulse@3600.h5")).unwrap();
    assert_eq!(f.member_names().unwrap().len(), 3);
    // Joining with different fields is refused.
    assert!(MetadataWriter::create(
        &m,
        MetadataOptions {
            sample_rate_numerator: 100,
            sample_rate_denominator: 1,
            subdir_cadence_secs: 3600,
            file_cadence_secs: 60,
            file_name: "pulse".into(),
        },
        &["count"],
    )
    .is_err());
}

#[test]
fn upstream_python_reader_agrees() {
    let Ok(python) = std::env::var("RDIGITAL_RF_PYTHON") else {
        eprintln!("RDIGITAL_RF_PYTHON unset; upstream comparison skipped");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_fixture(&dir.path().join("ion"));
    write_metadata(&dir.path().join("meta"));
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/check_writer.py");
    let status = std::process::Command::new(python)
        .arg(script)
        .arg(dir.path())
        .status()
        .unwrap();
    assert!(status.success(), "upstream digital_rf disagreed");
}
