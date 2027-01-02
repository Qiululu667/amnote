use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const PDF_TEXT_CHARS: usize = 500_000;
pub const PDF_BATCH: usize = 12;
pub const PDF_TIMEOUT: u64 = 180;

fn pdf_js_script() -> String {
    format!(
        r#"
ObjC.import('Quartz');
function run(argv){{
  const cap = {cap};
  const out = {{}};
  for (const p of argv){{
    try{{
      const doc = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(p));
      if (doc.isNil()){{ out[p] = null; continue; }}
      const s = doc.string;
      out[p] = s.isNil() ? '' : s.js.slice(0, cap);
    }}catch(e){{ out[p] = null; }}
  }}
  return JSON.stringify(out);
}}
"#,
        cap = PDF_TEXT_CHARS
    )
}

/// Extracts PDF text in batches using macOS `osascript -l JavaScript` (`Quartz` / `PDFKit`).
///
/// Returns `(texts, timed_out_paths)`:
/// - `Some(text)` when readable (`Some("")` for scanned PDFs without text layer),
/// - `None` when unreadable or timed out.
pub fn pdf_texts(
    paths: &[PathBuf],
    batch_size: usize,
    timeout_secs: u64,
) -> (HashMap<PathBuf, Option<String>>, HashSet<PathBuf>) {
    let mut out: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut slow: HashSet<PathBuf> = HashSet::new();
    if paths.is_empty() {
        return (out, slow);
    }

    let step = batch_size.max(1);
    let script = pdf_js_script();
    let timeout = Duration::from_secs(timeout_secs.max(1));

    for chunk in paths.chunks(step) {
        let mut cmd = Command::new("osascript");
        cmd.args(["-l", "JavaScript", "-e", &script]);
        for p in chunk {
            cmd.arg(p);
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => {
                for p in chunk {
                    out.insert(p.clone(), None);
                }
                continue;
            }
        };

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let stdout_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = stdout_pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });
        let stderr_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = stderr_pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });

        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        loop {
            match child.try_wait() {
                Ok(Some(_status)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(_) => break,
            }
        }

        let stdout_bytes = stdout_handle.join().unwrap_or_default();
        let _ = stderr_handle.join();

        if timed_out {
            for p in chunk {
                slow.insert(p.clone());
                out.insert(p.clone(), None);
            }
            continue;
        }

        let stdout_str = String::from_utf8_lossy(&stdout_bytes);
        let parsed: HashMap<String, Option<String>> =
            serde_json::from_str(stdout_str.trim()).unwrap_or_default();

        for p in chunk {
            let key = p.to_string_lossy();
            let val = parsed.get(key.as_ref()).cloned().flatten();
            out.insert(p.clone(), val);
        }
    }

    (out, slow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pdf_texts_empty_input() {
        let (out, slow) = pdf_texts(&[], PDF_BATCH, 5);
        assert!(out.is_empty());
        assert!(slow.is_empty());
    }

    #[test]
    fn test_pdf_texts_nonexistent_file_returns_none() {
        let missing = PathBuf::from("/tmp/__amnote_nonexistent_test_doc__.pdf");
        let (out, slow) = pdf_texts(std::slice::from_ref(&missing), PDF_BATCH, 15);
        assert_eq!(out.get(&missing), Some(&None));
        assert!(slow.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_pdf_texts_real_pdf_extract_via_pdfkit() {
        // Build a minimal valid PDF 1.4 document with embedded Helvetica text.
        let mut pdf = Vec::<u8>::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = vec![0usize];

        let objs: [&[u8]; 5] = [
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n",
            b"4 0 obj\n<< /Length 49 >>\nstream\nBT /F1 18 Tf 20 80 Td (Hello AMNote PDFKit) Tj ET\nendstream\nendobj\n",
            b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        ];
        for obj in objs {
            offs.push(pdf.len());
            pdf.extend_from_slice(obj);
        }
        let xref_pos = pdf.len();
        pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for &off in &offs[1..] {
            pdf.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                xref_pos
            )
            .as_bytes(),
        );

        let p = std::env::temp_dir().join(format!(
            "amnote_test_pdfkit_{}.pdf",
            std::process::id()
        ));
        std::fs::write(&p, &pdf).unwrap();
        let (out, slow) = pdf_texts(std::slice::from_ref(&p), PDF_BATCH, 15);
        let _ = std::fs::remove_file(&p);

        assert!(slow.is_empty());
        let extracted = out
            .get(&p)
            .and_then(|v| v.as_deref())
            .unwrap_or("");
        assert!(
            extracted.contains("Hello AMNote PDFKit"),
            "unexpected PDFKit output: {:?}",
            extracted
        );
    }
}
