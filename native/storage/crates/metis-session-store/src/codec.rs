use std::io;
use std::sync::{Arc, OnceLock};

use zstd::bulk::{Compressor, Decompressor};
use zstd::dict::{DecoderDictionary, EncoderDictionary};

pub const CODEC_RAW: i64 = 0;
pub const CODEC_ZSTD: i64 = 1;
pub const CODEC_ZSTD_CDICT: i64 = 2;
pub const DEFAULT_PI_DICT_ID: &str = "pi-struct-v1";

static DEFAULT_DICT_CELL: OnceLock<Option<Vec<u8>>> = OnceLock::new();

pub struct ZstdCodecs {
    pub level: i32,
    pub small_inline_cutoff: usize,
    pub dict_max_bytes: usize,
    raw_dict: Option<Vec<u8>>,
    plain_enc: Option<Compressor<'static>>,
    plain_dec: Decompressor<'static>,
    dict_enc: Option<Compressor<'static>>,
    dict_dec: Option<Decompressor<'static>>,
    _cdict: Option<Arc<EncoderDictionary<'static>>>,
    _ddict: Option<Arc<DecoderDictionary<'static>>>,
}

impl ZstdCodecs {
    pub fn new(
        level: i32,
        small_inline_cutoff: usize,
        dict_max_bytes: usize,
        dict_bytes: Option<&[u8]>,
    ) -> io::Result<Self> {
        let plain_dec = Decompressor::new()?;
        Ok(Self {
            level,
            small_inline_cutoff,
            dict_max_bytes,
            raw_dict: dict_bytes.filter(|b| !b.is_empty()).map(|b| b.to_vec()),
            plain_enc: None,
            plain_dec,
            dict_enc: None,
            dict_dec: None,
            _cdict: None,
            _ddict: None,
        })
    }

    fn ensure_plain_enc(&mut self) -> io::Result<&mut Compressor<'static>> {
        if self.plain_enc.is_none() {
            self.plain_enc = Some(Compressor::new(self.level)?);
        }
        Ok(self.plain_enc.as_mut().unwrap())
    }

    fn ensure_dict_enc(&mut self) -> io::Result<Option<&mut Compressor<'static>>> {
        if self.dict_enc.is_some() {
            return Ok(self.dict_enc.as_mut());
        }
        let Some(raw) = self.raw_dict.as_deref() else {
            return Ok(None);
        };
        let cd = Arc::new(EncoderDictionary::copy(raw, self.level));
        let ce = {
            let cd_ref: &'static EncoderDictionary<'static> =
                unsafe { &*(Arc::as_ptr(&cd) as *const EncoderDictionary<'static>) };
            Compressor::with_prepared_dictionary(cd_ref)?
        };
        self._cdict = Some(cd);
        self.dict_enc = Some(ce);
        Ok(self.dict_enc.as_mut())
    }

    fn ensure_dict_dec(&mut self) -> io::Result<&mut Decompressor<'static>> {
        if self.dict_dec.is_some() {
            return Ok(self.dict_dec.as_mut().unwrap());
        }
        let raw = self.raw_dict.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "entry uses CODEC_ZSTD_CDICT but database has no dictionary",
            )
        })?;
        let dd = Arc::new(DecoderDictionary::copy(raw));
        let de = {
            let dd_ref: &'static DecoderDictionary<'static> =
                unsafe { &*(Arc::as_ptr(&dd) as *const DecoderDictionary<'static>) };
            Decompressor::with_prepared_dictionary(dd_ref)?
        };
        self._ddict = Some(dd);
        self.dict_dec = Some(de);
        Ok(self.dict_dec.as_mut().unwrap())
    }

    pub fn compress_hot(&mut self, raw: &[u8]) -> io::Result<(i64, Vec<u8>)> {
        let len = raw.len();
        if len < self.small_inline_cutoff {
            return Ok((CODEC_RAW, raw.to_vec()));
        }
        if len <= self.dict_max_bytes
            && let Some(enc) = self.ensure_dict_enc()?
        {
            let comp = enc.compress(raw)?;
            if comp.len() < len {
                return Ok((CODEC_ZSTD_CDICT, comp));
            }
            return Ok((CODEC_RAW, raw.to_vec()));
        }
        let comp = self.ensure_plain_enc()?.compress(raw)?;
        if comp.len() < len {
            Ok((CODEC_ZSTD, comp))
        } else {
            Ok((CODEC_RAW, raw.to_vec()))
        }
    }

    pub fn decompress(&mut self, codec: i64, body: &[u8], raw_len: usize) -> io::Result<Vec<u8>> {
        match codec {
            CODEC_RAW => Ok(body.to_vec()),
            CODEC_ZSTD => self.plain_dec.decompress(body, raw_len),
            CODEC_ZSTD_CDICT => self.ensure_dict_dec()?.decompress(body, raw_len),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown payload codec: {other}"),
            )),
        }
    }

    pub fn compress_cold_block(raw: &[u8], cold_level: i32) -> io::Result<Vec<u8>> {
        zstd::bulk::compress(raw, cold_level)
    }

    pub fn decompress_cold_block(&mut self, body: &[u8], raw_len: usize) -> io::Result<Vec<u8>> {
        self.plain_dec.decompress(body, raw_len)
    }
}

pub fn train_cover_dict(samples: &[Vec<u8>], max_dict_bytes: usize) -> io::Result<Vec<u8>> {
    let slices: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
    zstd::dict::from_samples(&slices, max_dict_bytes)
}

pub fn default_pi_dict() -> Option<&'static [u8]> {
    DEFAULT_DICT_CELL
        .get_or_init(|| {
            let mut samples: Vec<Vec<u8>> = Vec::with_capacity(96);
            for i in 0..32u32 {
                let ts = format!("2026-12-09T12:{:02}:{:02}.123Z", i % 60, (i * 7) % 60);
                let prev = i.saturating_sub(1);
                samples.push(
                    format!(
                        concat!(
                            r#"{{"type":"message","id":"e{i:04x}","parentId":"e{prev:04x}","timestamp":"{ts}","#,
                            r#""message":{{"role":"assistant","provider":"anthropic","model":"claude-sonnet-4","#,
                            r#""api":"anthropic-messages","content":[{{"type":"thinking","thinking":"Inspecting file."}},"#,
                            r#"{{"type":"toolCall","id":"call_{i}","name":"read","arguments":{{"path":"src/index.ts","offset":1}}}}],"#,
                            r#""usage":{{"input":1240,"output":320,"cacheRead":8400,"cacheWrite":150,"totalTokens":10110,"#,
                            r#""cost":{{"input":0.001,"output":0.002,"cacheRead":0.0005,"cacheWrite":0.0001,"total":0.0036}}}},"#,
                            r#""stopReason":"toolUse","timestamp":1765281600000}}}}"#
                        ),
                        i = i,
                        prev = prev,
                        ts = ts,
                    )
                    .into_bytes(),
                );
                samples.push(
                    format!(
                        concat!(
                            r#"{{"type":"message","id":"t{i:04x}","parentId":"e{i:04x}","timestamp":"{ts}","#,
                            r#""message":{{"role":"toolResult","toolCallId":"call_{i}","toolName":"bash","#,
                            r#""content":[{{"type":"text","text":"Command exited with code 0\nsrc/tui-host/cli.ts"}}],"#,
                            r#""isError":false,"timestamp":1765281601000}}}}"#
                        ),
                        i = i,
                        ts = ts,
                    )
                    .into_bytes(),
                );
                samples.push(
                    format!(
                        concat!(
                            r#"{{"type":"custom","id":"c{i:04x}","parentId":"t{i:04x}","timestamp":"{ts}","#,
                            r#""customType":"metis-condense","data":{{"version":1,"archived":true,"toolCallId":"call_{i}"}}}}"#
                        ),
                        i = i,
                        ts = ts,
                    )
                    .into_bytes(),
                );
            }
            train_cover_dict(&samples, 16 * 1024).ok()
        })
        .as_deref()
}
