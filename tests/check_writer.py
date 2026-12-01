#!/usr/bin/env python3
"""Read the tests/writer.rs fixture with upstream digital_rf and check it exactly."""
import sys

import digital_rf
import numpy as np

BLOCKS = [(3599 * 100 + 40, 150), (3600 * 100 + 300, 7), (3600 * 100 + 307, 93), (3600 * 100 + 950, 5)]


def value(k):
    k = np.asarray(k, dtype=np.uint64)
    return ((k % 4096).astype(np.float32) * np.float32(0.5)
            + 1j * (-(k % 1000).astype(np.float32) - np.float32(0.25))).astype(np.complex64)


def main(root):
    reader = digital_rf.DigitalRFReader(root)
    assert reader.get_channels() == ['ion'], reader.get_channels()
    props = reader.get_properties('ion')
    assert props['is_complex'] and props['num_subchannels'] == 1
    assert props['samples_per_second'] == 100
    first, last = reader.get_bounds('ion')
    assert (first, last) == (BLOCKS[0][0], BLOCKS[-1][0] + BLOCKS[-1][1] - 1), (first, last)
    blocks = reader.get_continuous_blocks(first, last, 'ion')
    assert blocks == {BLOCKS[0][0]: 150, BLOCKS[1][0]: 100, BLOCKS[3][0]: 5}, blocks
    for start, count in blocks.items():
        data = reader.read_vector_1d(start, count, 'ion')
        assert data.dtype == np.complex64, data.dtype
        assert np.array_equal(data, value(np.arange(start, start + count))), start

    meta = digital_rf.DigitalMetadataReader(root + '/meta')
    assert meta.get_fields() == ['count', 'gain', 'header', 'label', 'taps'], meta.get_fields()
    assert meta.get_samples_per_second() == 100
    records = meta.read(BLOCKS[0][0], BLOCKS[-1][0] + 1)
    assert list(records) == [b[0] for b in BLOCKS], list(records)
    for i, (start, count) in enumerate(BLOCKS):
        r = records[start]
        assert int(r['count']) == count
        assert float(r['gain']) == 0.5 * i
        assert np.array_equal(r['header'], np.array([i, 0xaa, 0x55], dtype=np.uint8))
        label = r['label']
        label = label.decode() if isinstance(label, bytes) else str(label)
        assert label == f'block {i}', label
        assert np.array_equal(r['taps'], np.array([0.25, -1.5, i], dtype=np.float32))
    print('upstream digital_rf', digital_rf.__version__, 'agrees with rdigital_rf writer')


if __name__ == '__main__':
    main(sys.argv[1])
