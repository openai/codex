//! Entropy data for JPEG block averages (T.81, Annexes C, F and G).
//! Huffman tables borrow the input. Reading only the bytes a code needs
//! keeps the stream at the marker when a restart interval ends.

pub(super) fn marker(bytes: &mut &[u8]) -> Option<u8> {
    *bytes = bytes.strip_prefix(&[0xff])?;
    while let Some(rest) = bytes.strip_prefix(&[0xff]) {
        *bytes = rest;
    }
    bytes.split_off_first().copied()
}

#[derive(Default)]
pub(super) struct Bits<'a> {
    pub(super) bytes: &'a [u8],
    pending: u32,
    left: u8,
}

impl<'a> Bits<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            ..Default::default()
        }
    }

    pub(super) fn restart(&mut self, index: usize) -> Option<()> {
        self.left = 0;
        (marker(&mut self.bytes)? == 0xd0 + (index % 8) as u8).then_some(())
    }

    // At most eleven bits for an 8-bit DC difference.
    pub(super) fn read(&mut self, count: u8) -> Option<i16> {
        while self.left < count {
            let byte = *self.bytes.split_off_first()?;
            if byte == 0xff {
                self.bytes = self.bytes.strip_prefix(&[0])?;
            }
            self.pending = (self.pending << 8) | u32::from(byte);
            self.left += 8;
        }
        self.left -= count;
        Some((self.pending >> self.left) as i16 & ((1 << count) - 1))
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Huffman<'a> {
    counts: &'a [u8],
    symbols: &'a [u8],
}

impl<'a> Huffman<'a> {
    pub(super) fn parse(bytes: &mut &'a [u8]) -> Option<Self> {
        let counts = bytes.split_off(..16)?;
        let mut total = 0;
        let mut free = 1;
        for &count in counts {
            total += usize::from(count);
            free = free * 2 - i32::from(count);
            // The all-ones code must remain free for padding.
            if free <= 0 || total > 256 {
                return None;
            }
        }
        let symbols = bytes.split_off(..total)?;
        Some(Self { counts, symbols })
    }

    fn symbol(&self, bits: &mut Bits<'_>) -> Option<u8> {
        let mut code = 0;
        let mut offset = 0;
        for &count in self.counts {
            let count = usize::from(count);
            code = 2 * code + bits.read(/*count*/ 1)? as usize;
            if code < count {
                return self.symbols.get(offset + code).copied();
            }
            // Longer codes start after those assigned at this length.
            code -= count;
            offset += count;
        }
        None
    }

    pub(super) fn difference(&self, bits: &mut Bits<'_>) -> Option<i16> {
        let size = self.symbol(bits)?;
        if size > 11 {
            return None;
        }
        let value = bits.read(size)?;
        let range = 1 << size;
        Some(if value < range / 2 {
            value + 1 - range
        } else {
            value
        })
    }

    pub(super) fn skip_ac(&self, bits: &mut Bits<'_>) -> Option<()> {
        let mut remaining = 63_u8;
        while remaining != 0 {
            let symbol = self.symbol(bits)?;
            if symbol == 0 {
                break;
            }
            let size = symbol & 15;
            if size > 10 || (size == 0 && symbol != 0xf0) {
                return None;
            }
            remaining = remaining.checked_sub((symbol >> 4) + 1)?;
            bits.read(size)?;
        }
        Some(())
    }
}
