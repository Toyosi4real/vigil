//! Undoes the compression exporters may put on a request: gzip (RFC 1952), which an OpenTelemetry Collector uses
//! unless told otherwise, and zlib (RFC 1950), which HTTP calls `deflate`. Both wrap a DEFLATE stream (RFC 1951).

/// Why a body could not be unpacked.
#[derive(Debug, PartialEq)]
pub enum Trouble {
    /// It would come to more bytes than allowed. A few kilobytes can be made to unpack to gigabytes.
    TooLarge,
    Damaged(&'static str),
}

type Result<T> = std::result::Result<T, Trouble>;

const CUT_SHORT: Trouble = Trouble::Damaged("it ends too early");

/// Reads bits, lowest first, as DEFLATE packs them.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
    held: u64,
    count: u32,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0, held: 0, count: 0 }
    }
    fn fill(&mut self) {
        while self.count <= 56 && self.at < self.bytes.len() {
            self.held |= (self.bytes[self.at] as u64) << self.count;
            self.at += 1;
            self.count += 8;
        }
    }
    fn skip(&mut self, count: u32) -> Result<()> {
        if count > self.count {
            return Err(CUT_SHORT);
        }
        self.held >>= count;
        self.count -= count;
        Ok(())
    }
    /// The next `count` bits, 16 at most.
    fn take(&mut self, count: u32) -> Result<u32> {
        self.fill();
        let out = (self.held & ((1 << count) - 1)) as u32;
        self.skip(count)?;
        Ok(out)
    }
    /// Drops what is left of the byte being read, and gives back whole bytes that were read ahead.
    fn align(&mut self) {
        self.at -= (self.count / 8) as usize;
        (self.held, self.count) = (0, 0);
    }
    fn whole(&mut self, count: usize) -> Result<&'a [u8]> {
        let out = self.bytes.get(self.at..self.at.saturating_add(count)).ok_or(CUT_SHORT)?;
        self.at += count;
        Ok(out)
    }
}

/// The longest code DEFLATE allows, in bits.
const LONGEST: usize = 15;

/// A Huffman code as one table over the next `LONGEST` bits: each entry holds a symbol and the length of its code,
/// with a length of 0 where no code matches.
struct Code(Vec<(u16, u8)>);

impl Code {
    fn new(lengths: &[u8]) -> Result<Self> {
        let mut count = [0u32; LONGEST + 1];
        for length in lengths {
            count[*length as usize] += 1;
        }
        count[0] = 0;
        let mut next = [0u32; LONGEST + 2];
        for length in 1..=LONGEST {
            next[length + 1] = (next[length] + count[length]) << 1;
            if next[length] + count[length] > 1 << length {
                return Err(Trouble::Damaged("it holds an impossible code"));
            }
        }
        let bits = lengths.iter().copied().max().unwrap_or(0).max(1) as usize;
        let mut table = vec![(0, 0); 1 << bits];
        for (symbol, length) in lengths.iter().enumerate().filter(|(_, length)| **length > 0) {
            let code = next[*length as usize];
            next[*length as usize] += 1;
            // Codes are written highest bit first, and bits are read lowest first.
            let first = (code.reverse_bits() >> (32 - *length as u32)) as usize;
            for slot in (first..table.len()).step_by(1 << length) {
                table[slot] = (symbol as u16, *length);
            }
        }
        Ok(Self(table))
    }

    fn read(&self, bits: &mut Bits) -> Result<usize> {
        bits.fill();
        let (symbol, length) = self.0[bits.held as usize & (self.0.len() - 1)];
        if length == 0 {
            return Err(Trouble::Damaged("it holds a code that was never defined"));
        }
        bits.skip(length as u32)?;
        Ok(symbol as usize)
    }
}

const LENGTH_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LENGTH_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DISTANCE_BASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DISTANCE_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
/// The order the lengths of the code-length code are written in.
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// The two codes a block defines for itself: for literals and lengths, and for distances.
fn codes(bits: &mut Bits) -> Result<(Code, Code)> {
    let (literals, distances, lengths) = (bits.take(5)? as usize + 257, bits.take(5)? as usize + 1, bits.take(4)? as usize + 4);
    let mut first = [0u8; 19];
    for slot in &ORDER[..lengths] {
        first[*slot] = bits.take(3)? as u8;
    }
    let code = Code::new(&first)?;
    let mut all: Vec<u8> = Vec::with_capacity(literals + distances);
    while all.len() < literals + distances {
        let (value, times) = match code.read(bits)? {
            16 => (*all.last().ok_or(Trouble::Damaged("it repeats a length before there is one"))?, 3 + bits.take(2)?),
            17 => (0, 3 + bits.take(3)?),
            18 => (0, 11 + bits.take(7)?),
            length => (length as u8, 1),
        };
        all.resize(all.len() + times as usize, value);
    }
    if all.len() > literals + distances {
        return Err(Trouble::Damaged("it defines too many codes"));
    }
    Ok((Code::new(&all[..literals])?, Code::new(&all[literals..])?))
}

fn inflate(bits: &mut Bits, most: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let last = bits.take(1)? == 1;
        let (literal, distance) = match bits.take(2)? {
            0 => {
                bits.align();
                let sizes = bits.whole(4)?;
                let (size, check) = (u16::from_le_bytes([sizes[0], sizes[1]]), u16::from_le_bytes([sizes[2], sizes[3]]));
                if size != !check {
                    return Err(Trouble::Damaged("a stored block has the wrong size"));
                }
                out.extend_from_slice(bits.whole(size as usize)?);
                if out.len() > most {
                    return Err(Trouble::TooLarge);
                }
                if last { return Ok(out) } else { continue }
            }
            1 => {
                let lengths: Vec<u8> = (0..288).map(|symbol| match symbol { 0..=143 => 8, 144..=255 => 9, 256..=279 => 7, _ => 8 }).collect();
                (Code::new(&lengths)?, Code::new(&[5; 30])?)
            }
            2 => codes(bits)?,
            _ => return Err(Trouble::Damaged("there is no such kind of block")),
        };
        loop {
            match literal.read(bits)? {
                byte @ 0..=255 => out.push(byte as u8),
                256 => break,
                symbol => {
                    let slot = symbol - 257;
                    let length = *LENGTH_BASE.get(slot).ok_or(Trouble::Damaged("it holds a length that does not exist"))? as usize + bits.take(LENGTH_EXTRA[slot] as u32)? as usize;
                    let slot = distance.read(bits)?;
                    let back = *DISTANCE_BASE.get(slot).ok_or(Trouble::Damaged("it holds a distance that does not exist"))? as usize + bits.take(DISTANCE_EXTRA[slot] as u32)? as usize;
                    let from = out.len().checked_sub(back).ok_or(Trouble::Damaged("it copies from before its start"))?;
                    if back >= length {
                        out.extend_from_within(from..from + length);
                    } else {
                        // The copy reads bytes it has only just written.
                        for index in from..from + length {
                            out.push(out[index]);
                        }
                    }
                }
            }
            if out.len() > most {
                return Err(Trouble::TooLarge);
            }
        }
        if last {
            return Ok(out);
        }
    }
}

/// Unpacks a gzip body, of one member or several, to at most `most` bytes.
pub fn gzip(bytes: &[u8], most: usize) -> Result<Vec<u8>> {
    let mut bits = Bits::new(bytes);
    let mut out = Vec::new();
    loop {
        let head = bits.whole(10)?;
        if head[..3] != [0x1f, 0x8b, 8] {
            return Err(Trouble::Damaged("it does not start as gzip does"));
        }
        let flags = head[3];
        if flags & 4 != 0 {
            let size = bits.whole(2)?;
            bits.whole(u16::from_le_bytes([size[0], size[1]]) as usize)?;
        }
        // A file name and a comment, each ended by a zero byte.
        for flag in [8, 16] {
            while flags & flag != 0 && bits.whole(1)? != [0] {}
        }
        if flags & 2 != 0 {
            bits.whole(2)?;
        }
        let part = inflate(&mut bits, most - out.len())?;
        bits.align();
        let tail = bits.whole(8)?;
        if tail[..4] != crc32fast::hash(&part).to_le_bytes() || tail[4..] != (part.len() as u32).to_le_bytes() {
            return Err(Trouble::Damaged("its checksum does not match"));
        }
        if out.is_empty() { out = part } else { out.extend(part) }
        if bits.at == bytes.len() {
            return Ok(out);
        }
    }
}

/// Unpacks a zlib body, which is what `Content-Encoding: deflate` means, to at most `most` bytes.
pub fn zlib(bytes: &[u8], most: usize) -> Result<Vec<u8>> {
    let mut bits = Bits::new(bytes);
    let head = bits.whole(2)?;
    if head[0] & 15 != 8 || u16::from_be_bytes([head[0], head[1]]) % 31 != 0 || head[1] & 32 != 0 {
        return Err(Trouble::Damaged("it does not start as zlib does"));
    }
    let out = inflate(&mut bits, most)?;
    bits.align();
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in out.chunks(5_552) {
        for byte in chunk {
            a += *byte as u32;
            b += a;
        }
        (a, b) = (a % 65_521, b % 65_521);
    }
    if bits.whole(4)? != (b << 16 | a).to_be_bytes() {
        return Err(Trouble::Damaged("its checksum does not match"));
    }
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn unhex(text: &str) -> Vec<u8> {
        text.as_bytes().chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap()).collect()
    }
    /// What the streams below were made from: text whose every line repeats most of the one before, then bytes that do not compress.
    fn original() -> Vec<u8> {
        let mut out: Vec<u8> = (0..400).flat_map(|i| format!("span {i} of run {}; ", i * i % 97).into_bytes()).collect();
        let mut x = 1u32;
        out.extend((0..300).map(|_| { x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345); (x >> 16) as u8 }));
        out
    }

    // Written by Python's zlib: at level 9, and with the fixed codes, both as gzip; and as a zlib stream.
    const DYNAMIC: &str = "1f8b08000000000002ff6d995d88964514c75348901209a1e8c3da282ff2229f33e7998f27ade84b0da970b335fb302b5b0b3177fd884459ecc2dc0b73cd0a342c3568f38bc8a084248dc4042982223293cab42e0cea2232722fca60e7fc87f7ffdebd1c66e6fdcf9973ce6fce3c4b7b1e7fb6a3ea58dcddb164f9f91f933b96fe6f906c906183cb867ad8a0d9d00c1b6a9b12862d3e5b9c1fb6846cd13c26daba799d942d21ff55932d29ab1113acd9628a5d9e26d01cb3c95447974da6db2ca65bedff4c78b051a6bcc9bb1393ae26cbb4c7ec5a67da25afe54cbccf139d896fb2ab9c89aff3169d896feca04c7d6d6b99fac6269a7a6fba4c7dca16131ff216d5c4bbec5335f1294f5413ef2d5c4cbccbbb56139ff2d9ab890f793f8a983111265e6c14c4677729d467536deaeb2cb536f59a75d5a65e6c94a9b7a5e0f9ece6dac4a7acb436f1d1d2c4c4471b65e2a3add590c95734d10b2def1d89f04a527dddba1fef69d33e906b7c2407fa446ef60d1d46a8e8c882d0c10647c71f948224d4144ac153c08540611922056f4814e2a169cd835851b244a1948a8e122f2aa567ac2989a3a7548f810a428c543662a2e2121b2a41a9a2429584ca597254f492b656c65453f94c9e8a6c0a548a536cadd72951514f0d57fe8af0d00831a471049a4689464ddd4aacc6b742ad09addc6b622b1a9b44639ad675a4aa5aff4c2a214952b172a9943628554d7e90ca93bba40a6d5049be972a312cab866909cc02970568cdc4b123202d8809d40299056c81f240712dc2e12fe0adc7dc86924940dc1a7703a1d414c7192c806e83b935d5030176939902d516715c82a4002fe63654d0a460afb9a080af0586721515e0d78aad80bf82719e4ab780c00136068180c10a7d0d614540615b0e14364449cd241370d880272071c4384ff89482c5b0c53673539bff68580b780ccd00b26dcdf36d424064780a4886470165781e54c60979be1009b88c1307981119203322086846a405bed3490167d35cd0d9221c784626147c36135f4a058046fe81d0c853301af90c4823ef23dfab0598461d01a7516f006ad425901af52bb6690dc0eaa28368b86e82d6360cb446154e6d7a9b82d7b65d10dbd481d86004900d96246ecd04d4069b806d300cdc06eb006e5baea1ae520a709ba9a6ee14e4c6a8c06b45fec7d446186fc081dfb65107809b431c006e8e7300b839d855740e0efc76981ae8581df86dc7ef0a809b8983c981df01ada65070ba02e026af6895ad4394ba4debeab97705c0d1bc02e0e85e0170b4afc2c9ed007034b045cf6cfa00706b61c16f2b3dce71897205bf313750c97305c0cd0505c02d301c975a07805b497600b8609ca312ef00f0001b23c301e0861607800bc6c5565239f0db80e694c1e7c06f03a403c023c63902ae2b000e5bdd66ae6ff31fa18d96c89a0170db5acdd710077ec353e0373c0a80c3f300384ec8f375ca01e03871001c91018023820070449ae76ba12b006e9a0b805b8417cdb56929006e26bedc3af01bf9077e17ef4c91f3190047de07bea4bba2c9b6f50070d41b001c75090047fd8adc6c38001cf5b000b86906c0312c71158edc32b982dfb65d00dcd481df6004f80d96246efc1c000e36153db7ed1600178c4bad487489ba5757e0db4cd20a61077a6394f25ad476bb82de26ac69b301f01b1b05c0e190861f0e140037076b45e7a045038ea94ac7aa15bf7c68017033713029f81d302e51706ac54f375a34e095d938291400f798ab94642afcfaa400b825ad0a27b7160fde989ba858a8d0fb9982df7848765ca2b4e037e62abf253b7e01d402e0f69aecb8d42a008ef764001c0fca8e1f3115000fb03132140037b428002e1847cfb00a7e1bd054197c0a7e1b2015008f18c70fc95a001c3606b81600b7ff00c0a1a5cd5bb802e0b6b59aaf210a7ec353e0373c5af363be02e03821cfd72905c071e2003822c3b7fb1ee139d23c5f0bb500b8692e006e11eedb7c5229006e26bedc2af88dfc03bf91a781bf0929008ebc0f7c49d7a203c77a89eb4de0cf5a0a80a37e456e361400473d2c006e9a237d98d3a201878d5b262df86ddb05c0a18e3f2c2af80d96246efcb4782f37ef150db8ed36f1675105c0b11c75af5ae0db4ca915c20a7adba8e2d1dc4cd47b6b416f7c316bb301f01b1b2d1eceb11e3f2128000e07377c0e45037e7eea677d2f2c9c31f4f3d0acb31fffb8eaaa936b471c941fba968c9db6a07bed9c5dfd53e69ce91ab7f2ab35db8f4d99f5c0a4f8ee530f1f1fb962d3e7a7ae786efd63df6d1eb8e6d6f0fb1dcfdf33e6dc81c1e3a75f5c7fe28645f7fedb75b2a7636860ef83176e383cfac4fd5fec9a3c7d73e7d79d6f8cda7ae6834f478ddb74f7fb23aedee3fa654be7d4d77ac3c0ecb3cdf84bcff52ffb6bd3aacb1eb96dffa2def5637be61c1971e524bdf9e54fc6bf3d66cc6e7da96feec02dbf3ebd6cf0a6bd875eb964c7fc23df1ffd69dec93f0f8ebe60c15ba7266cbb56d67ef3c4e11df7f5dd387ae1ab5bdf5bb4f3cd872e9adab3fac32fa75d3cf8f6c4637b86b6fdb66fc5f54baedb387df5e1c177d6ecfb76dd86d3bb9fbcb3b3fbd4169df0cfdc5d1f2d9df7e88cdebe033bd7cdbebcf7d0d1b9bf4cd43dfd33bbb7af5cbe60feebcffcb1b8ebf66de3671e1ef9f7fe8d77fd07e77a840abd1f0000";
    const FIXED: &str = "1f8b08000000000002ff2b2e48cc533050c84f53282a0532ac158a410286300143a880114cc0042a600c13b0840a98c0b59841454c612246a65011339888314c8d39dc5c98391630113398559630110b986b0ce10e368689c05d6c04d3668870b3394c08ee6a73239810dcdd7011b8bb8de1f6c11d6e06570577b925cc778670a71bc39d0577bb392c688de06e378499650477bc294ca311dcf196b0a032823bde04e64523b8e32de1110577bd09dc2cb8eb2de11ae1ae3785bb0bee7a0b9808dcf166302f1ac31d6f040b5363b8e32d601a8de18e37852717b8e38d60be36863bde0216f7c670c79bc1fc638c48337047c01d6f085785703c2cb88c11ae870999c05d6f0273aa09dcf5c6307799c05d6f085705773ddc2844c8c382d904ee780b984b4de08e37876713b8e3cde1aae08e37879b658921646a80a1d1d410c37853230c47981a6338d5d404dd3fa6a6189e3635c3081a53738c0034b5c00866534b8cc83033c0883233438c883533c2887e33638c446266829194cc4c31129c991946b23433c748bc66161849dccc123d1f981b60641673438c2c656e8491f1cc8d31b2a7b90946263637c5c8eae666180582b93946b1616e8151b8985b62144116061805958521467166618451e85918a3978c162618c5a7852946216b618651145b98a397d716161885ba852566c96f80513d581a62d421964618158da531466d6469825e63599aa2576a9666e8f59ea5397ad5686981a1c612dd1c43030374cb0c0d0c319c646880e9724303630c0f1a1a98608483a181294670191a9861a92a31c2ded0c002b3b234b0c4ac2d11d52ca2ba44aa68e1429869c71051d3226a4c44558ba832912a5b44556e8691ae0d0d3193bf21a2be3545e8b5c4c84c86881ad704d13630c4c89a86469839d81051e95a22f49a60940786886ad7022e648651b6181a6116418648152f42af254681668854f7c28300a9f285270c63cc52d41051fdc20b5b4344fd6b8850678a51741b226a6033841866456088a8838d11eeb3c4a8560c11b530dc38442d0cafa20c4d306b3243443d0caff00c1135b139429d2946f56988541723c4ccb1e8b5c0628725a65b10f531c2cd880a19ee3553ccd68421a246468414a24a468428a25246843ca25646c490296683c810512f23621c5131235206a26646a42044d58c486966986d3a43a4ca19ee66a4da199ec211d533222720d5cf7021cc46a921a28246e43f440d8dc8a7883a1a919f11953422df9b63b6ab0d11d534a21c41d4d388f206515123ca25444d8d28bfccb1740d107535520fc212b3dc44d4d6706588da1a510a5b60e9db20d5d770ef226a6cb8eb103536a28e4054d988bac402b36b6688a8b5117513a2da46d461887a1b51d7212a6eb8719618bd4a43a48a1b2e6482d13b45d4dc08556698669963da6881c561981e3042d4df708f1a212a70788018212a7078c019212a7078001b1960c48311a2fe36426835c388562344fd0d8f7e23a40a1c2e8499988c10f5b719a2ab698891388d902a70b8f390bacaf01ea2a10996aeab2966df155181233aaf880a1cd17b4554e088eeab2166e6364254e0880e2c529f19ee3e44050eefc222ea6f78d163648459441921d5df08bd6618459e1152050e0f02a40a1c9e308c308b5a2344050e2f928d1015b821429d1146116f84a8c0cd106298558611a20287572d46880adc10a1ce1cbda63242d4dff00acdc818b3e23342d4dff00ad20851819b23d4196154b84648153842cc048b5e532c769861718b39a69b111538dc6b2698cd102344fd8d082944fd8d085144058e087944058e882153cce69411a20247c438a20247a40c44058e4841880a1c91d24c319b8546481538dccd4815383c852375aee16e41aac0e142988d5b2344fd8dc87f88fa1b699cc91c333f232a7044be37c36ca41b2175b2e1e6212a70447983a8c011e512a20247945fe6989d0d2344058e280f912a70b89b11153842990566296c8ed9653242aabfe1de4554e070d721ea6f441d81a8bf1175890566c7cf08518123ea26a43e37dcb7880adc10a1ce02bd4a34b2c0e8bd1a2155df702143f44ad808517b235419639a85d1ed3642aabde10eb3c4e20144fd8df028a20247048825e6c08131a2028707b0b101463c182375c0115a8d31a2d5d80073e4c318a902870b6126266344fd6d8650678191388d0d30876e8c913ae0067031cc4c618ca8c04d117a8d313299b121e6e89331a20287675a6343cccc6d8c34e08dd06b815158181b628c9f1923ea6fc440b2116611658c547f23f41a638e251b618e001a2355e0f0d16423cca2d618518123c6931115386240d9087310d31851819b21c430ab0c6344050eaf5a8c1115b821421dc630ac31a2fe865768c6c698159f31a2fe865790c6880adc1ca10e7320d918a90247886156e0c6481538dc0e44058e700b96b1706344050ef79a096633c418517f23420a517f2342d4047330df1851812362c814b339658ca8c011318ea8c01129c314db7c8429664a33c56c161a2355e070372355e0f0146e8a654a05a902870b61366e8d11f53722ff21ea6f443e35c39c13324654e0887c6f86d9483746ea8123ccb3c02c6fcc30a7b58c111538a2fc32c7ec6c18232a704479885481c3dd6c8e3131678cd40147886176998c91ea6fb877111538c27598138bc688fa1b5197586076fc8c91c6cbe1a187d40187fbd602735ad4185181238cc3e8bd1a2355df70210bf44ad818517bc355210d9ac38530fadec648b53762c60c8b0710f537c2a34803e708f33087108c11153822802d31e301a9030ed47aacae31dbfbf7a3df21dff6deaf9179d8ceb8dff05e5811bf7b7a5a7be4aa0e9bc85761c2d5975a17deb00909d5375f971a7d8ba972c699c752657df13767f6cbdb9bbd73aef0e5fdb56fd9ad276d7d773473fdfe873d2c50f8ddbf318275c251ce3bc16757597bcc0cba1c34976dfeabad87d88467786e62945b63d4613827c86d6aa1597ff8374b59b15f1d255f67d488c738eece2dece32f883cce28ad6f6c3bf180ec525eded5c6bd7571fd76cf324a96596d3c3c597045caf1dba71e243cfcbc9f93217dd163d5058a86ed57938eaef0afd3e3cc9e327f43eeca7951dc6e050ddbcebbf32c5baa7563cdef05afb757aa14294ff26838ba6c79ebf6eb3d139eac4e76094a7b3cc758f567dcaa5dc509b1de8575fb56f6844b161e3e15f754cb784d4760dac2ead2f4945999eff3c39c16c8061e65fabe7b922b00e77a840abd1f0000";
    const ZLIB: &str = "78da6d995d88964514c75348901209a1e8c3da282ff2229f33e7998f27ade84b0da970b335fb302b5b0b3177fd884459ecc2dc0b73cd0a342c3568f38bc8a084248dc4042982223293cab42e0cea2232722fca60e7fc87f7ffdebd1c66e6fdcf9973ce6fce3c4b7b1e7fb6a3ea58dcddb164f9f91f933b96fe6f906c906183cb867ad8a0d9d00c1b6a9b12862d3e5b9c1fb6846cd13c26daba799d942d21ff55932d29ab1113acd9628a5d9e26d01cb3c95447974da6db2ca65bedff4c78b051a6bcc9bb1393ae26cbb4c7ec5a67da25afe54cbccf139d896fb2ab9c89aff3169d896feca04c7d6d6b99fac6269a7a6fba4c7dca16131ff216d5c4bbec5335f1294f5413ef2d5c4cbccbbb56139ff2d9ab890f793f8a983111265e6c14c4677729d467536deaeb2cb536f59a75d5a65e6c94a9b7a5e0f9ece6dac4a7acb436f1d1d2c4c4471b65e2a3add590c95734d10b2def1d89f04a527dddba1fef69d33e906b7c2407fa446ef60d1d46a8e8c882d0c10647c71f948224d4144ac153c08540611922056f4814e2a169cd835851b244a1948a8e122f2aa567ac2989a3a7548f810a428c543662a2e2121b2a41a9a2429584ca597254f492b656c65453f94c9e8a6c0a548a536cadd72951514f0d57fe8af0d00831a471049a4689464ddd4aacc6b742ad09addc6b622b1a9b44639ad675a4aa5aff4c2a214952b172a9943628554d7e90ca93bba40a6d5049be972a312cab866909cc02970568cdc4b123202d8809d40299056c81f240712dc2e12fe0adc7dc86924940dc1a7703a1d414c7192c806e83b935d5030176939902d516715c82a4002fe63654d0a460afb9a080af0586721515e0d78aad80bf82719e4ab780c00136068180c10a7d0d614540615b0e14364449cd241370d880272071c4384ff89482c5b0c53673539bff68580b780ccd00b26dcdf36d424064780a4886470165781e54c60979be1009b88c1307981119203322086846a405bed3490167d35cd0d9221c784626147c36135f4a058046fe81d0c853301af90c4823ef23dfab0598461d01a7516f006ad425901af52bb6690dc0eaa28368b86e82d6360cb446154e6d7a9b82d7b65d10dbd481d86004900d96246ecd04d4069b806d300cdc06eb006e5baea1ae520a709ba9a6ee14e4c6a8c06b45fec7d446186fc081dfb65107809b431c006e8e7300b839d855740e0efc76981ae8581df86dc7ef0a809b8983c981df01ada65070ba02e026af6895ad4394ba4debeab97705c0d1bc02e0e85e0170b4afc2c9ed007034b045cf6cfa00706b61c16f2b3dce71897205bf313750c97305c0cd0505c02d301c975a07805b497600b8609ca312ef00f0001b23c301e0861607800bc6c5565239f0db80e694c1e7c06f03a403c023c63902ae2b000e5bdd66ae6ff31fa18d96c89a0170db5acdd710077ec353e0373c0a80c3f300384ec8f375ca01e03871001c91018023820070449ae76ba12b006e9a0b805b8417cdb56929006e26bedc3af01bf9077e17ef4c91f3190047de07bea4bba2c9b6f50070d41b001c75090047fd8adc6c38001cf5b000b86906c0312c71158edc32b982dfb65d00dcd481df6004f80d96246efc1c000e36153db7ed1600178c4bad487489ba5757e0db4cd20a61077a6394f25ad476bb82de26ac69b301f01b1b05c0e190861f0e140037076b45e7a045038ea94ac7aa15bf7c68017033713029f81d302e51706ac54f375a34e095d938291400f798ab94642afcfaa400b825ad0a27b7160fde989ba858a8d0fb9982df7848765ca2b4e037e62abf253b7e01d402e0f69aecb8d42a008ef764001c0fca8e1f3115000fb03132140037b428002e1847cfb00a7e1bd054197c0a7e1b2015008f18c70fc95a001c3606b81600b7ff00c0a1a5cd5bb802e0b6b59aaf210a7ec353e0373c5af363be02e03821cfd72905c071e2003822c3b7fb1ee139d23c5f0bb500b8692e006e11eedb7c5229006e26bedc2af88dfc03bf91a781bf0929008ebc0f7c49d7a203c77a89eb4de0cf5a0a80a37e456e361400473d2c006e9a237d98d3a201878d5b262df86ddb05c0a18e3f2c2af80d96246efcb4782f37ef150db8ed36f1675105c0b11c75af5ae0db4ca915c20a7adba8e2d1dc4cd47b6b416f7c316bb301f01b1b2d1eceb11e3f2128000e07377c0e45037e7eea677d2f2c9c31f4f3d0acb31fffb8eaaa936b471c941fba968c9db6a07bed9c5dfd53e69ce91ab7f2ab35db8f4d99f5c0a4f8ee530f1f1fb962d3e7a7ae786efd63df6d1eb8e6d6f0fb1dcfdf33e6dc81c1e3a75f5c7fe28645f7fedb75b2a7636860ef83176e383cfac4fd5fec9a3c7d73e7d79d6f8cda7ae6834f478ddb74f7fb23aedee3fa654be7d4d77ac3c0ecb3cdf84bcff52ffb6bd3aacb1eb96dffa2def5637be61c1971e524bdf9e54fc6bf3d66cc6e7da96feec02dbf3ebd6cf0a6bd875eb964c7fc23df1ffd69dec93f0f8ebe60c15ba7266cbb56d67ef3c4e11df7f5dd387ae1ab5bdf5bb4f3cd872e9adab3fac32fa75d3cf8f6c4637b86b6fdb66fc5f54baedb387df5e1c177d6ecfb76dd86d3bb9fbcb3b3fbd4169df0cfdc5d1f2d9df7e88cdebe033bd7cdbebcf7d0d1b9bf4cd43dfd33bbb7af5cbe60feebcffcb1b8ebf66de3671e1ef9f7fe8d77fd07df356578";

    #[test]
    fn streams_another_program_packed_come_out_as_they_went_in() {
        for packed in [DYNAMIC, FIXED] {
            assert_eq!(gzip(&unhex(packed), 1 << 20).unwrap(), original());
        }
        assert_eq!(zlib(&unhex(ZLIB), 1 << 20).unwrap(), original());
        // Stored as it is, with a file name in the header; and two members one after the other.
        let stored = unhex("1f8b08080000000002ff612e74787400010d00f2ff6b6570742061732069742069730f36a2260d000000");
        assert_eq!(gzip(&stored, 100).unwrap(), b"kept as it is");
        assert_eq!(gzip(&[stored.clone(), stored].concat(), 100).unwrap(), b"kept as it iskept as it is");
        assert_eq!(gzip(&unhex("1f8b08000000000002ff03000000000000000000"), 100).unwrap(), b"");
    }

    #[test]
    fn a_body_that_would_unpack_to_more_than_allowed_is_stopped_there() {
        let size = original().len();
        assert_eq!(gzip(&unhex(DYNAMIC), size - 1), Err(Trouble::TooLarge));
        assert_eq!(gzip(&unhex(DYNAMIC), size).unwrap().len(), size);
    }

    #[test]
    fn a_damaged_body_is_an_error_wherever_the_damage_is_and_never_a_panic() {
        for whole in [unhex(DYNAMIC), unhex(FIXED)] {
            for length in (0..whole.len()).step_by(7).chain(whole.len() - 9..whole.len()) {
                assert!(gzip(&whole[..length], 1 << 20).is_err(), "cut to {length}");
            }
            // Every bit of the start, where the codes are defined, and then one bit of every eleventh byte.
            let bits = (80..1_000).chain((1_000..whole.len() * 8).step_by(89));
            for bit in bits {
                let mut bent = whole.clone();
                bent[bit / 8] ^= 1 << (bit % 8);
                assert!(gzip(&bent, 1 << 20).map_or(true, |out| out == original()), "bit {bit}");
            }
        }
        assert_eq!(gzip(b"{\"resourceSpans\":[]}", 100), Err(Trouble::Damaged("it does not start as gzip does")));
        assert!(zlib(b"{}", 100).is_err());
    }
}
