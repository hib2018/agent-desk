use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_ATTACHMENTS: usize = 4;
pub const MAX_IMAGE_BYTES: usize = 3 * 1024 * 1024;

pub struct Attachment {
    pub name: String,
    pub size: usize,
    dir: PathBuf,
    mime: &'static str,
}

impl Attachment {
    pub fn from_paste(text: &str, remaining: usize) -> io::Result<Option<Self>> {
        let text = text.trim();
        let text = text
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(text);
        if text.chars().any(char::is_control) || text.contains("://") {
            return Ok(None);
        }
        let path = Path::new(text);
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            return Ok(None);
        };
        let mime = match ext.to_ascii_lowercase().as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            _ => return Ok(None),
        };
        if !path.is_absolute() && !path.is_file() {
            return Ok(None);
        }
        if !path.is_file() {
            return Err(io::Error::other("添付する画像ファイルが見つかりません"));
        }
        if remaining == 0 {
            return Err(io::Error::other("添付は4枚・合計3 MiBまでです"));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(remaining as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > remaining {
            return Err(io::Error::other("添付画像の合計が3 MiBを超えています"));
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        Self::snapshot(name, mime, bytes).map(Some)
    }

    pub fn from_acp(content: &Value, index: usize, remaining: usize) -> io::Result<Self> {
        let (mime, extension) = match content["mimeType"].as_str() {
            Some("image/png") => ("image/png", "png"),
            Some("image/jpeg") => ("image/jpeg", "jpg"),
            _ => return Err(io::Error::other("未対応の画像形式です")),
        };
        let data = content["data"]
            .as_str()
            .ok_or_else(|| io::Error::other("画像データがありません"))?;
        let bytes = decode_base64(data, remaining)
            .ok_or_else(|| io::Error::other("画像データが不正か上限を超えています"))?;
        Self::snapshot(format!("image-{index}.{extension}"), mime, bytes)
    }

    fn snapshot(name: String, mime: &'static str, bytes: Vec<u8>) -> io::Result<Self> {
        if bytes.len() < 12
            || !bytes.starts_with(if mime == "image/png" {
                b"\x89PNG\r\n\x1a\n"
            } else {
                b"\xff\xd8\xff"
            })
        {
            return Err(io::Error::other("画像の形式がファイル名と一致しません"));
        }
        // Rex の一時ファイルが消えても同じ画像を表示・送信できるよう、作業ツリー外に控えを置く。
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("agent-desk-image-{}-{stamp}", std::process::id()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        let attachment = Self {
            name,
            size: bytes.len(),
            dir,
            mime,
        };
        fs::write(attachment.path(), bytes)?;
        Ok(attachment)
    }

    fn path(&self) -> PathBuf {
        self.dir.join(if self.mime == "image/png" {
            "image.png"
        } else {
            "image.jpg"
        })
    }

    pub fn preview(&self) -> io::Result<()> {
        crate::workspace::preview_image(&self.path(), true)
    }

    pub fn block(&self) -> io::Result<Value> {
        let mut bytes = Vec::new();
        File::open(self.path())?
            .take(self.size as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() != self.size {
            return Err(io::Error::other("添付画像の一時ファイルが変わりました"));
        }
        Ok(json!({"type": "image", "mimeType": self.mime, "data": base64(&bytes)}))
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn decode_base64(text: &str, limit: usize) -> Option<Vec<u8>> {
    let chunks = text.as_bytes().chunks_exact(4);
    if !chunks.remainder().is_empty() || chunks.len() > limit.div_ceil(3) {
        return None;
    }
    let mut out = Vec::with_capacity(chunks.len() * 3);
    let value = |byte| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let count = chunks.len();
    for (i, chunk) in chunks.enumerate() {
        let (a, b) = (value(chunk[0])?, value(chunk[1])?);
        out.push(a << 2 | b >> 4);
        if chunk[2] == b'=' {
            if i + 1 != count || chunk[3] != b'=' || b & 15 != 0 {
                return None;
            }
            break;
        }
        let c = value(chunk[2])?;
        out.push(b << 4 | c >> 2);
        if chunk[3] == b'=' {
            if i + 1 != count || c & 3 != 0 {
                return None;
            }
            break;
        }
        out.push(c << 6 | value(chunk[3])?);
    }
    (out.len() <= limit).then_some(out)
}

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(ALPHABET[usize::from(a >> 2)] as char);
        out.push(ALPHABET[usize::from((a & 3) << 4 | b >> 4)] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[usize::from((b & 15) << 2 | c >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[usize::from(c & 63)] as char
        } else {
            '='
        });
    }
    out
}

#[test]
fn attachment_snapshots_and_encodes_image_bytes() {
    assert_eq!(base64(b"f"), "Zg==");
    assert_eq!(base64(b"fo"), "Zm8=");
    assert_eq!(base64(b"foo"), "Zm9v");
    assert!(
        Attachment::from_paste("https://example.org/example.png", 100)
            .unwrap()
            .is_none()
    );
    let path = std::env::temp_dir().join(format!(
        "agent-desk-attachment-test-{}.png",
        std::process::id()
    ));
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    use std::io::Write;
    file.write_all(b"\x89PNG\r\n\x1a\n1234").unwrap();
    drop(file);
    let too_large = Attachment::from_paste(path.to_str().unwrap(), 11);
    let image = Attachment::from_paste(path.to_str().unwrap(), 12);
    fs::remove_file(path).unwrap();
    assert!(too_large.is_err());
    let image = image.unwrap().unwrap();
    assert_eq!(
        image.block().unwrap(),
        json!({"type":"image","mimeType":"image/png","data":"iVBORw0KGgoxMjM0"})
    );
}

#[test]
fn acp_images_decode_only_inline_bounded_data() {
    assert_eq!(decode_base64("Zg==", 1).as_deref(), Some(b"f".as_slice()));
    assert_eq!(decode_base64("Zm8=", 2).as_deref(), Some(b"fo".as_slice()));
    assert_eq!(decode_base64("Zm9v", 2), None);
    assert_eq!(decode_base64("Zg==AAAA", 8), None);
    let block = json!({"type":"image","mimeType":"image/png","data":"iVBORw0KGgoxMjM0"});
    let image = Attachment::from_acp(&block, 1, 12).unwrap();
    assert_eq!(image.name, "image-1.png");
    assert_eq!(image.block().unwrap(), block);
}
