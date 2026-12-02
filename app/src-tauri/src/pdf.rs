//! Esportazione PDF: stampa la webview (con il contenuto "da stampa" già preparato
//! dall'interfaccia) sulla stampante virtuale "Stampa su file" di GTK, senza finestre.

#[cfg(target_os = "linux")]
#[tauri::command]
pub async fn export_pdf(window: tauri::WebviewWindow, path: String, width: f64, height: f64, margin: f64, quality: Option<String>) -> Result<u64, String> {
    use std::sync::mpsc;
    use std::time::Duration;

    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let uri = url_from_path(&path)?;
    window
        .with_webview(move |wv| {
            use webkit2gtk::{PrintOperation, PrintOperationExt};

            // La stampante virtuale che scrive su file: il suo nome è tradotto nella lingua del sistema
            // (es. "Stampa su file"), quindi lo chiediamo al catalogo di traduzioni di GTK.
            let printer = gtk::glib::dgettext(Some("gtk30"), "Print to File").to_string();

            let settings = gtk::PrintSettings::new();
            settings.set_printer(&printer);
            settings.set("output-uri", Some(&uri));
            settings.set("output-file-format", Some("pdf"));
            settings.set_n_copies(1);

            let setup = gtk::PageSetup::new();
            let paper = gtk::PaperSize::new_custom("zikoffice", "ZikOffice", width, height, gtk::Unit::Points);
            setup.set_paper_size(&paper);
            for m in [gtk::PositionType::Top, gtk::PositionType::Bottom, gtk::PositionType::Left, gtk::PositionType::Right] {
                match m {
                    gtk::PositionType::Top => setup.set_top_margin(margin, gtk::Unit::Points),
                    gtk::PositionType::Bottom => setup.set_bottom_margin(margin, gtk::Unit::Points),
                    gtk::PositionType::Left => setup.set_left_margin(margin, gtk::Unit::Points),
                    _ => setup.set_right_margin(margin, gtk::Unit::Points),
                }
            }

            let op = PrintOperation::new(&wv.inner());
            op.set_print_settings(&settings);
            op.set_page_setup(&setup);
            let ok = tx.clone();
            op.connect_finished(move |_| { let _ = ok.send(Ok(())); });
            let fail = tx;
            op.connect_failed(move |_, err| { let _ = fail.send(Err(format!("Stampa non riuscita: {err}"))); });
            op.print();
        })
        .map_err(|e| e.to_string())?;

    let path_opt = path.clone();
    let qual = quality.unwrap_or_else(|| "medium".into());
    tauri::async_runtime::spawn_blocking(move || -> Result<u64, String> {
        rx.recv_timeout(Duration::from_secs(120)).map_err(|_| "L'esportazione PDF non ha risposto".to_string())??;
        let p = std::path::Path::new(&path_opt);
        let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            return Err("Il PDF non è stato creato".into());
        }
        optimize_pdf(p, &qual);
        Ok(std::fs::metadata(p).map(|m| m.len()).unwrap_or(size))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub async fn export_pdf(_path: String, _width: f64, _height: f64, _margin: f64, _quality: Option<String>) -> Result<u64, String> {
    Err("Su questo sistema usa Stampa → Salva come PDF".into())
}

/// Riduce la dimensione del PDF appena stampato in base alla qualità scelta (`high`, `medium`, `low`).
/// Scrive su un file temporaneo e sostituisce l'originale solo se il risultato è valido e più piccolo.
pub fn optimize_pdf(path: &std::path::Path, quality: &str) {
    let orig_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if orig_size == 0 {
        return;
    }
    let tmp = path.with_extension("tmp.pdf");
    let replace_if_smaller = |tmp: &std::path::Path| -> bool {
        let new_size = std::fs::metadata(tmp).map(|m| m.len()).unwrap_or(0);
        if new_size > 0 && new_size < orig_size && std::fs::rename(tmp, path).is_ok() {
            return true;
        }
        let _ = std::fs::remove_file(tmp);
        false
    };

    // Per qualità media/leggera proviamo prima Ghostscript (ricampiona le immagini e comprime i font).
    if matches!(quality, "medium" | "low") {
        let preset = if quality == "low" { "/screen" } else { "/ebook" };
        let ok = std::process::Command::new("gs")
            .args([
                "-sDEVICE=pdfwrite",
                "-dCompatibilityLevel=1.4",
                &format!("-dPDFSETTINGS={preset}"),
                "-dNOPAUSE",
                "-dQUIET",
                "-dBATCH",
            ])
            .arg(format!("-sOutputFile={}", tmp.to_string_lossy()))
            .arg(path)
            .status()
            .is_ok_and(|s| s.success());
        if ok && replace_if_smaller(&tmp) {
            return;
        }
    }

    // `mutool clean -gggg -z` (mupdf-tools) deduplica gli oggetti/font e comprime tutti i flussi senza perdita.
    let ok = std::process::Command::new("mutool")
        .arg("clean")
        .arg("-gggg")
        .arg("-z")
        .arg(path)
        .arg(&tmp)
        .status()
        .is_ok_and(|s| s.success());
    if ok && replace_if_smaller(&tmp) {
        return;
    }

    // Ripiego interno con lopdf se né gs né mutool sono presenti.
    if let Ok(mut doc) = lopdf::Document::load(path) {
        doc.prune_objects();
        doc.delete_zero_length_streams();
        doc.compress();
        if doc.save(&tmp).is_ok() {
            let _ = replace_if_smaller(&tmp);
        }
    }
}

#[cfg(target_os = "linux")]
fn url_from_path(path: &str) -> Result<String, String> {
    let abs = std::path::Path::new(path);
    if !abs.is_absolute() {
        return Err("Percorso non valido".into());
    }
    // Codifica come URI file:// (spazi e lettere accentate inclusi).
    let mut out = String::from("file://");
    for b in abs.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) { out.push(b as char); } else { out.push_str(&format!("%{b:02X}")); }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::optimize_pdf;
    use lopdf::{dictionary, Document, Object, Stream};

    #[test]
    fn optimize_pdf_reduces_uncompressed_pdf_size() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let repeated = "BT /F1 12 Tf 72 720 Td (Riga di prova molto ripetitiva) Tj ET\n".repeat(200);
        let stream_id = doc.add_object(Stream::new(dictionary! {}, repeated.into_bytes()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Contents" => stream_id,
        });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let dir = std::env::temp_dir().join(format!("zikoffice_pdf_opt_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample.pdf");
        doc.save(&path).unwrap();
        let before = std::fs::metadata(&path).unwrap().len();

        optimize_pdf(&path, "medium");
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after > 0 && after < before, "atteso PDF più piccolo: {after} < {before}");
        assert!(Document::load(&path).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
