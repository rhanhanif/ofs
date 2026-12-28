//! BLAKE3, default hash mode, as `specs/ofsfs.md` §6.1 fixes the use of it.
//!
//! One function is implemented and nothing else: the 32-byte hash of a message.
//! The extended output, the keyed mode and the derive-key mode are not part of this
//! filesystem, so they are not here — an implementation that carried them would be
//! an implementation with branches nothing calls, and §6.1 asks for only this one.
//!
//! The tree is the standard one: 1024-byte chunks, each chunk chained from 64-byte
//! blocks, the chunk chaining values combined pairwise as an unbalanced binary tree
//! whose left subtree is always the largest power of two. No allocation: the stack of
//! chaining values is a fixed array, because a filesystem hashes blocks and not
//! streams of unknown size.
//!
//! Requirements: `specs/ofsfs.md` F5, §6.1.

const IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

/// The message schedule's permutation, applied between rounds.
const MSG_PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

const CHUNK_START: u32 = 1 << 0;
const CHUNK_END: u32 = 1 << 1;
const PARENT: u32 = 1 << 2;
const ROOT: u32 = 1 << 3;

const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;

/// Deep enough for any input this kernel will ever hash: the stack holds one chaining
/// value per bit of the chunk count, and a 64 KiB block is 64 chunks.
const MAX_DEPTH: usize = 32;

/// The compression function's mixing step.
fn mix(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(mx);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(my);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

fn round(state: &mut [u32; 16], m: &[u32; 16]) {
    // Columns.
    mix(state, 0, 4, 8, 12, m[0], m[1]);
    mix(state, 1, 5, 9, 13, m[2], m[3]);
    mix(state, 2, 6, 10, 14, m[4], m[5]);
    mix(state, 3, 7, 11, 15, m[6], m[7]);
    // Diagonals.
    mix(state, 0, 5, 10, 15, m[8], m[9]);
    mix(state, 1, 6, 11, 12, m[10], m[11]);
    mix(state, 2, 7, 8, 13, m[12], m[13]);
    mix(state, 3, 4, 9, 14, m[14], m[15]);
}

fn permute(m: &mut [u32; 16]) {
    let mut permuted = [0u32; 16];
    for (slot, index) in permuted.iter_mut().zip(MSG_PERMUTATION.iter()) {
        *slot = m[*index];
    }
    *m = permuted;
}

/// The compression function: `cv` and a 64-byte block in, sixteen words out.
fn compress(
    cv: &[u32; 8],
    block: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut state = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        IV[0],
        IV[1],
        IV[2],
        IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    let mut m = *block;
    for round_index in 0..7 {
        round(&mut state, &m);
        if round_index < 6 {
            permute(&mut m);
        }
    }
    for index in 0..8 {
        state[index] ^= state[index + 8];
        state[index + 8] ^= cv[index];
    }
    state
}

fn block_words(bytes: &[u8; BLOCK_LEN]) -> [u32; 16] {
    let mut words = [0u32; 16];
    for (index, word) in words.iter_mut().enumerate() {
        let at = index * 4;
        *word = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    }
    words
}

/// A node whose chaining value has not been taken yet: the last block of a chunk, or
/// a parent. The root's bytes come from compressing this with `ROOT` set, and every
/// other use takes only its chaining value.
struct Output {
    cv: [u32; 8],
    block: [u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl Output {
    fn chaining_value(&self) -> [u32; 8] {
        let words = compress(&self.cv, &self.block, self.counter, self.block_len, self.flags);
        let mut cv = [0u32; 8];
        cv.copy_from_slice(&words[..8]);
        cv
    }

    fn root_bytes(&self) -> [u8; 32] {
        let words = compress(
            &self.cv,
            &self.block,
            self.counter,
            self.block_len,
            self.flags | ROOT,
        );
        let mut bytes = [0u8; 32];
        for (index, word) in words[..8].iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }
}

/// The output of one chunk: its last block, and the chaining value of everything
/// before it. `chunk` may be empty, which is one empty block with both the start and
/// end flags — the empty message's single chunk.
fn chunk_output(chunk: &[u8], counter: u64) -> Output {
    let block_count = if chunk.is_empty() {
        1
    } else {
        (chunk.len() + BLOCK_LEN - 1) / BLOCK_LEN
    };

    let mut cv = IV;
    for index in 0..block_count - 1 {
        let at = index * BLOCK_LEN;
        let mut block = [0u8; BLOCK_LEN];
        block.copy_from_slice(&chunk[at..at + BLOCK_LEN]);
        let flags = if index == 0 { CHUNK_START } else { 0 };
        let words = compress(&cv, &block_words(&block), counter, BLOCK_LEN as u32, flags);
        cv.copy_from_slice(&words[..8]);
    }

    let last_at = (block_count - 1) * BLOCK_LEN;
    let last = &chunk[last_at.min(chunk.len())..];
    let mut padded = [0u8; BLOCK_LEN];
    padded[..last.len()].copy_from_slice(last);
    let mut flags = CHUNK_END;
    if block_count == 1 {
        flags |= CHUNK_START;
    }
    Output {
        cv,
        block: block_words(&padded),
        counter,
        block_len: last.len() as u32,
        flags,
    }
}

fn parent_output(left: &[u32; 8], right: &[u32; 8]) -> Output {
    let mut block = [0u32; 16];
    block[..8].copy_from_slice(left);
    block[8..].copy_from_slice(right);
    Output {
        cv: IV,
        block,
        counter: 0,
        // A parent's block is the two 32-byte chaining values: 64 bytes, not 128.
        block_len: BLOCK_LEN as u32,
        flags: PARENT,
    }
}

/// The 32-byte hash of a message (`specs/ofsfs.md` §6.1).
pub fn hash(input: &[u8]) -> [u8; 32] {
    let chunk_count = if input.is_empty() {
        1
    } else {
        (input.len() + CHUNK_LEN - 1) / CHUNK_LEN
    };

    // Every chunk but the last goes on the stack as a chaining value; the merge rule
    // is the binary carry: after `n` chunks the stack holds the set bits of `n`.
    let mut stack = [[0u32; 8]; MAX_DEPTH];
    let mut depth = 0;
    for index in 0..chunk_count - 1 {
        let at = index * CHUNK_LEN;
        let mut cv = chunk_output(&input[at..at + CHUNK_LEN], index as u64).chaining_value();

        let mut carried = index + 1;
        while carried & 1 == 0 {
            depth -= 1;
            cv = parent_output(&stack[depth], &cv).chaining_value();
            carried >>= 1;
        }
        stack[depth] = cv;
        depth += 1;
    }

    let last_at = (chunk_count - 1) * CHUNK_LEN;
    let mut output = chunk_output(&input[last_at.min(input.len())..], (chunk_count - 1) as u64);
    while depth > 0 {
        depth -= 1;
        output = parent_output(&stack[depth], &output.chaining_value());
    }
    output.root_bytes()
}

/// The first 16 bytes, which is what a block carries (`specs/ofsfs.md` F5).
pub fn truncated(input: &[u8]) -> [u8; 16] {
    let digest = hash(input);
    let mut kept = [0u8; 16];
    kept.copy_from_slice(&digest[..16]);
    kept
}

/// The published vectors, asserted at boot (`specs/ofsfs.md` §6.1).
///
/// Each case's input is the vector file's repeating `0..=250` byte pattern. Three
/// lengths, not six: the compression function is what the first two break and the
/// tree is what the last one breaks, and the remaining three vectors are checked by
/// the host implementation when it writes an image.
pub fn self_test() {
    use crate::console;

    let mut pattern = alloc::vec![0u8; 31744];
    for (index, byte) in pattern.iter_mut().enumerate() {
        *byte = (index % 251) as u8;
    }

    let cases: [(usize, [u8; 16]); 4] = [
        (0, hex("af1349b9f5f9a1a6a0404dea36dcc949")),
        (1024, hex("42214739f095a406f3fc83deb889744a")),
        (1025, hex("d00278ae47eb27b34faecf67b4fe263f")),
        (31744, hex("62b6960e1a44bcc1eb1a611a8d6235b6")),
    ];

    for (length, expected) in cases {
        let actual = truncated(&pattern[..length]);
        console::print("[ofs-kernel] blake3: ");
        console::print_dec(length as u64);
        console::print(" bytes -> ");
        for byte in actual.iter() {
            console::print_hex_byte(*byte);
        }
        if actual == expected {
            console::println("");
        } else {
            console::print(" expected ");
            for byte in expected.iter() {
                console::print_hex_byte(*byte);
            }
            console::println("");
            console::println("[ofs-kernel] blake3: a published vector does not match");
            return;
        }
    }
    console::println("[ofs-kernel] blake3 self test passed");
}

/// Hex in, bytes out: the vectors above are quoted from the specification in hex.
fn hex(text: &str) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    let mut index = 0;
    let mut nibbles = text.bytes();
    while index < 16 {
        let high = nibbles.next().unwrap_or(b'0');
        let low = nibbles.next().unwrap_or(b'0');
        bytes[index] = (value(high) << 4) | value(low);
        index += 1;
    }
    bytes
}

fn value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => 0,
    }
}
