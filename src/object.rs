use anyhow::{Context, Result, ensure};

/// A header can span several physical lines (e.g. gpgsig or mergetag).
pub struct Object<'a> {
    pub headers: Vec<&'a [u8]>,
    pub message: &'a [u8],
}

impl<'a> Object<'a> {
    pub fn parse(raw: &'a [u8]) -> Result<Self> {
        let end = raw
            .windows(2)
            .position(|w| w == b"\n\n")
            .context("missing Git header terminator")?;
        let block = &raw[..end];
        let mut headers = Vec::new();
        let mut start = 0;
        for (i, b) in block.iter().enumerate() {
            if *b == b'\n' && block[i + 1] != b' ' {
                headers.push(&block[start..i]);
                start = i + 1;
            }
        }
        headers.push(&block[start..]);
        Ok(Self {
            headers,
            message: &raw[end + 2..],
        })
    }
    pub fn header(&self, prefix: &[u8]) -> Result<&'a [u8]> {
        self.headers
            .iter()
            .find_map(|h| h.strip_prefix(prefix))
            .with_context(|| format!("missing {}", String::from_utf8_lossy(prefix)))
    }
}

pub struct Identity<'a> {
    pub name: &'a [u8],
    pub email: &'a [u8],
    pub date: &'a [u8],
}

impl<'a> Identity<'a> {
    pub fn parse(raw: &'a [u8]) -> Result<Self> {
        let close = raw
            .iter()
            .rposition(|&b| b == b'>')
            .context("missing > in identity")?;
        let open = raw[..close]
            .iter()
            .rposition(|&b| b == b'<')
            .context("missing < in identity")?;
        ensure!(
            open > 0 && raw[open - 1] == b' ',
            "invalid identity separator"
        );
        Ok(Self {
            name: &raw[..open - 1],
            email: &raw[open + 1..close],
            date: &raw[close + 1..],
        })
    }
}
