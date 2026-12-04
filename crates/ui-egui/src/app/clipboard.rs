use super::keys::{color_image_png, paste_image_pixels};
use super::{SlideApp, Value, json};
use craft::platform::clipboard::{HTML, URI_LIST};
use craft::ui::runtime::commands::{ClipContent, ClipItem, ClipboardHandle};

/// Whether pasted `text` (and the clipboard's `html`) only name a picture that is on the clipboard
/// too, as a browser's Copy Image leaves them: the picture's address, perhaps followed by its alt
/// text, or HTML that is a lone `<img>`. Then Ctrl+V pastes the picture, as PowerPoint does.
/// Text with NULs is UTF-16 read as UTF-8 (Firefox's `text/x-moz-url`), never words to keep.
pub(crate) fn names_a_picture(text: &str, html: Option<&str>) -> bool {
    if text.contains('\0') {
        return true;
    }
    if let Some(h) = html
        && h.to_ascii_lowercase().contains("<img")
        && visible_text(h).trim().is_empty()
    {
        return true;
    }
    let mut lines = text.trim().lines();
    let first = lines.next().unwrap_or("").trim();
    let link = ["http://", "https://", "file://", "data:image/"].iter().any(|p| first.to_ascii_lowercase().starts_with(p));
    link && !first.contains(char::is_whitespace) && lines.count() <= 1
}

/// The picture files a `text/uri-list` (or plain text in that form) names, when every line is a
/// local `file://` address of a picture; otherwise none, so the text pastes as text.
pub(crate) fn picture_files(list: &str) -> Vec<String> {
    const PICTURES: [&str; 11] = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "emf", "wmf", "svg"];
    let lines: Vec<&str> = list.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    let mut paths = Vec::new();
    for line in &lines {
        let Some(rest) = line.strip_prefix("file://") else { return Vec::new() };
        // `file:///path` or `file://localhost/path`.
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        let Some(path) = percent_decode(rest).filter(|p| p.starts_with('/')) else { return Vec::new() };
        let picture =
            std::path::Path::new(&path).extension().and_then(|e| e.to_str()).is_some_and(|e| PICTURES.contains(&e.to_ascii_lowercase().as_str()));
        if !picture {
            return Vec::new();
        }
        paths.push(path);
    }
    paths
}

/// `%XX` escapes decoded; `None` for a broken escape or bytes that are not UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The text of an HTML fragment outside its tags (and outside comments and `<style>`/`<script>`
/// bodies, which browsers sometimes put around a copied picture).
fn visible_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0;
    while i < html.len() {
        let rest = &lower[i..];
        let skip_to = |end: &str| rest.find(end).map(|e| i + e + end.len()).unwrap_or(html.len());
        if rest.starts_with("<!--") {
            i = skip_to("-->");
        } else if rest.starts_with("<style") {
            i = skip_to("</style>");
        } else if rest.starts_with("<script") {
            i = skip_to("</script>");
        } else if rest.starts_with('<') {
            i = skip_to(">");
        } else {
            let end = rest.find('<').map_or(html.len(), |e| i + e);
            out.push_str(&html[i..end]);
            i = end;
        }
    }
    out.replace("&nbsp;", " ")
}

impl SlideApp {
    /// Copies or cuts the selection and offers the engine's reply to the installed clipboard.
    pub(crate) fn publish_clipboard(&mut self, ctx: &egui::Context, cut: bool) {
        let command = if cut { "edit.cut" } else { "edit.copy" };
        if let Ok(reply) = self.run(command, json!({})) {
            self.offer_clipboard(ctx, &reply);
        }
    }

    /// Offers an already executed copy reply without executing the command again.
    pub(crate) fn offer_clipboard(&mut self, ctx: &egui::Context, reply: &Value) {
        let text = reply.get("text").and_then(Value::as_str).unwrap_or("");
        let html = reply.get("html").and_then(Value::as_str).filter(|html| !html.is_empty());
        let mut items = if self.session.clipboard.slides.is_empty()
            && let Some(html) = html
        {
            vec![ClipItem::Html(html.into()), ClipItem::Text(text.into())]
        } else if !text.is_empty() {
            vec![ClipItem::Text(text.into())]
        } else {
            vec![]
        };
        // The shapes and slides themselves, for another DeckCraft window. Offered even when the
        // copy has no text (a plain ellipse), so the clipboard no longer holds older text that
        // Ctrl+V would paste instead.
        if let Some(bytes) = self.session.clipboard.transfer().and_then(|t| serde_json::to_vec(&t).ok()) {
            items.push(ClipItem::custom(deckcraft_engine::CLIPBOARD_MIME, bytes));
        }
        if items.is_empty() {
            return;
        }
        if let Err(error) = ClipboardHandle::of(ctx).offer(&items) {
            self.set_status(error.to_string());
        }
    }

    /// Pastes this event's content, or reads the installed clipboard for a bare paste chord.
    pub(crate) fn paste(&mut self, ctx: &egui::Context, pasted: Option<ClipContent>) {
        let result = (|| -> Result<(), String> {
            let clipboard = ClipboardHandle::of(ctx);
            let pasted = pasted.unwrap_or_default();
            if let Some(image) = pasted.image {
                return self.paste_picture(&image);
            }
            // Shapes or slides a DeckCraft window copied, this one or another.
            if let Some(clip) = clipboard
                .read(&[deckcraft_engine::CLIPBOARD_MIME])
                .ok()
                .flatten()
                .and_then(|flavor| serde_json::from_slice::<Value>(&flavor.data).ok())
            {
                return self.run("edit.paste", json!({ "clip": clip })).map(|_| ());
            }
            let event_text = pasted.text.filter(|text| !text.is_empty());
            // Picture files copied in a file manager arrive as `file://` addresses.
            let uri_list = clipboard.read(&[URI_LIST]).ok().flatten().and_then(|flavor| String::from_utf8(flavor.data).ok());
            let pictures = picture_files(uri_list.as_deref().or(event_text.as_deref()).unwrap_or(""));
            if !pictures.is_empty() {
                for path in pictures {
                    self.run("insert.picture", json!({ "path": path }))?;
                }
                return Ok(());
            }
            let read_image = || -> Result<Option<egui::ColorImage>, String> {
                let Some(image) = clipboard.read_image().map_err(|e| e.to_string())? else { return Ok(None) };
                let size = [image.width as usize, image.height as usize];
                paste_image_pixels(size)?;
                Ok(Some(egui::ColorImage::from_rgba_unmultiplied(size, &image.rgba)))
            };
            if event_text.is_none()
                && let Some(image) = read_image()?
            {
                return self.paste_picture(&image);
            }
            let html = clipboard
                .read(&[HTML])
                .map_err(|e| e.to_string())?
                .map(|flavor| String::from_utf8(flavor.data).map_err(|e| format!("invalid clipboard HTML: {e}")))
                .transpose()?
                .filter(|html| !html.is_empty());
            if event_text.as_deref().is_some_and(|text| names_a_picture(text, html.as_deref()))
                && let Some(image) = read_image()?
            {
                return self.paste_picture(&image);
            }
            let text = match event_text {
                Some(text) => Some(text.to_string()),
                None => clipboard.read_text().map_err(|e| e.to_string())?.filter(|text| !text.is_empty()),
            };
            let mut params = json!({});
            if let Some(text) = text {
                params["text"] = json!(text);
            }
            if let Some(html) = html {
                params["html"] = json!(html);
            }
            self.run("edit.paste", params).map(|_| ())
        })();
        if let Err(error) = result {
            self.set_status(error);
        }
    }

    pub(super) fn paste_picture(&mut self, image: &egui::ColorImage) -> Result<(), String> {
        let png = color_image_png(image)?;
        self.run("insert.picture", json!({"name": "Pasted image.png", "data": deckcraft_engine::cmd::base64_encode(&png)})).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::picture_files;

    /// Picture files copied in a file manager paste as pictures; anything else in the list keeps
    /// the whole paste as text.
    #[test]
    fn only_lists_of_local_pictures_paste_as_pictures() {
        let two = "file:///home/u/My%20Pics/a.PNG\r\nfile:///tmp/b.jpg\r\n";
        assert_eq!(picture_files(two).len(), 2);
        assert!(picture_files(two)[0].contains("My Pics"));
        assert!(picture_files("file:///tmp/a.png\nfile:///tmp/notes.txt").is_empty());
        assert!(picture_files("https://example.com/a.png").is_empty());
        assert!(picture_files("see file:///tmp/a.png").is_empty());
        assert!(picture_files("").is_empty());
    }
}
