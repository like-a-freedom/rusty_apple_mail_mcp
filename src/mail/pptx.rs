//! PPTX to plain text converter.
//!
//! Converts `Microsoft PowerPoint` presentations (`.pptx`) to plain text for `LLM` consumption.
//! `.pptx` files are `ZIP` archives containing `XML`. This module extracts text from slides
//! and concatenates them with slide separators.

use std::io::Cursor;

use quick_xml::XmlVersion;

use crate::mail::extract::ExtractionError;

/// Convert PPTX bytes to plain text string.
///
/// # Arguments
///
/// * `bytes` - Raw PPTX file bytes
///
/// # Returns
///
/// Plain text string on success, `ExtractionError` on failure.
///
/// # Example
///
/// ```rust
/// use rusty_apple_mail_mcp::mail::pptx::pptx_to_text;
///
/// // Assuming you have PPTX bytes
/// // let text = pptx_to_text(&pptx_bytes)?;
/// ```
///
/// # Errors
///
/// Returns [`ExtractionError`] if the PPTX cannot be parsed or has no slides.
pub fn pptx_to_text(bytes: &[u8]) -> Result<String, ExtractionError> {
    // Unzip the archive
    let cursor = Cursor::new(bytes);
    let mut archive =
        zip::read::ZipArchive::new(cursor).map_err(|_| ExtractionError::InvalidZip)?;

    let mut budget = crate::mail::extract::MAX_DECOMPRESSED_BYTES;
    let mut read = |path: &str| {
        let xml = crate::mail::extract::read_zip_entry_to_string(&mut archive, path, budget)?;
        budget -= xml.len() as u64;
        Ok::<_, ExtractionError>(xml)
    };
    let ids = slide_ids(&read("ppt/presentation.xml")?)?;
    if ids.is_empty() {
        return Err(ExtractionError::EmptyDocument);
    }
    let mut targets = slide_targets(&read("ppt/_rels/presentation.xml.rels")?)?;
    let mut result = String::new();
    let mut has_text = false;
    for (index, id) in ids.iter().enumerate() {
        let path = targets.remove(id).ok_or_else(|| {
            ExtractionError::InvalidFormat("Unresolved or duplicate slide reference".into())
        })?;
        let text = extract_slide_text(&read(&path)?)?;
        has_text |= !text.trim().is_empty();
        result.push_str(&format!("Slide {}:\n\n", index + 1));
        result.push_str(&text);
        result.push_str("\n\n");
    }
    if !has_text {
        return Err(ExtractionError::EmptyDocument);
    }
    Ok(result.trim().to_owned())
}

fn visit_elements(
    xml: &str,
    tag: &str,
    ancestors: &[&str],
    mut visit: impl FnMut(&quick_xml::events::BytesStart<'_>) -> Result<(), ExtractionError>,
) -> Result<(), ExtractionError> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut parents = Vec::new();
    loop {
        let event = reader
            .read_event()
            .map_err(|e| ExtractionError::XmlParse(e.to_string()))?;
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let name = e.name();
                let local = name.as_ref().rsplit(':').next().unwrap_or_default();
                if local == tag && parents.as_slice() == ancestors {
                    visit(e)?;
                }
                if matches!(event, Event::Start(_)) {
                    parents.push(local.to_owned());
                }
            }
            Event::End(_) => {
                parents.pop();
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

fn slide_ids(xml: &str) -> Result<Vec<String>, ExtractionError> {
    let mut ids = Vec::new();
    visit_elements(xml, "sldId", &["presentation", "sldIdLst"], |entry| {
        for attr in entry.attributes() {
            let attr = attr.map_err(|e| ExtractionError::XmlParse(e.to_string()))?;
            if attr.key.as_ref().ends_with(":id") {
                ids.push(attr.value.to_string());
                return Ok(());
            }
        }
        Err(ExtractionError::InvalidFormat(
            "Missing slide relationship ID".into(),
        ))
    })?;
    Ok(ids)
}

fn slide_targets(xml: &str) -> Result<std::collections::HashMap<String, String>, ExtractionError> {
    let mut targets = std::collections::HashMap::new();
    visit_elements(xml, "Relationship", &["Relationships"], |entry| {
        let mut attrs = std::collections::HashMap::new();
        for attr in entry.attributes() {
            let attr = attr.map_err(|e| ExtractionError::XmlParse(e.to_string()))?;
            attrs.insert(attr.key.as_ref().to_owned(), attr.value.to_string());
        }
        if !attrs
            .get("Type")
            .is_some_and(|kind| kind.ends_with("/slide"))
            || attrs
                .get("TargetMode")
                .is_some_and(|mode| mode != "Internal")
        {
            return Ok(());
        }
        if let (Some(id), Some(target)) = (attrs.remove("Id"), attrs.remove("Target")) {
            let name = target
                .strip_prefix("slides/")
                .or_else(|| target.strip_prefix("/ppt/slides/"))
                .filter(|s| s.ends_with(".xml") && !s.contains(['/', '\\']))
                .ok_or_else(|| ExtractionError::InvalidFormat("Invalid slide path".into()))?;
            if targets.insert(id, format!("ppt/slides/{name}")).is_some() {
                return Err(ExtractionError::InvalidFormat(
                    "Duplicate slide relationship".into(),
                ));
            }
        }
        Ok(())
    })?;
    Ok(targets)
}

fn resolve_xml_reference(
    reference: &quick_xml::events::BytesRef<'_>,
) -> Result<String, ExtractionError> {
    if let Some(character) = reference
        .resolve_char_ref()
        .map_err(|error| ExtractionError::XmlParse(error.to_string()))?
    {
        return Ok(character.to_string());
    }

    let name = reference.as_ref();
    quick_xml::escape::resolve_predefined_entity(name)
        .map(str::to_owned)
        .ok_or_else(|| ExtractionError::XmlParse(format!("Unrecognized XML entity: &{name};")))
}

/// Extract text content from a slide XML.
fn extract_slide_text(xml: &str) -> Result<String, ExtractionError> {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    let mut reader = Reader::from_str(xml);
    let mut text_parts = Vec::new();
    let mut current_text = String::new();
    let mut in_text = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let binding = e.name();
                let local_name = binding
                    .as_ref()
                    .rsplit(':')
                    .next()
                    .unwrap_or(binding.as_ref());

                if local_name == "t" {
                    in_text = true;
                    current_text.clear();
                }
            }
            Ok(Event::Text(e)) if in_text => {
                let text = e.xml_content(XmlVersion::Implicit1_0);
                current_text.push_str(&text);
            }
            Ok(Event::GeneralRef(reference)) if in_text => {
                current_text.push_str(&resolve_xml_reference(&reference)?);
            }
            Ok(Event::End(e)) => {
                let binding = e.name();
                let local_name = binding
                    .as_ref()
                    .rsplit(':')
                    .next()
                    .unwrap_or(binding.as_ref());

                if local_name == "t" {
                    in_text = false;
                    text_parts.push(std::mem::take(&mut current_text));
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(ExtractionError::XmlParse(format!("Slide parse error: {e}")));
            }
            _ => {}
        }
    }

    Ok(text_parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_minimal_pptx() -> Vec<u8> {
        use std::io::Write;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::write::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default();

            // [Content_Types].xml
            zip.start_file("[Content_Types].xml", options).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
</Types>"#,
            )
            .unwrap();

            // _rels/.rels
            zip.start_file("_rels/.rels", options).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#,
            )
            .unwrap();

            // ppt/_rels/presentation.xml.rels
            zip.start_file("ppt/_rels/presentation.xml.rels", options)
                .unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
</Relationships>"#,
            )
            .unwrap();

            // ppt/presentation.xml
            zip.start_file("ppt/presentation.xml", options).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:sldIdLst>
    <p:sldId id="256" r:id="rId1" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/>
  </p:sldIdLst>
</p:presentation>"#,
            )
            .unwrap();

            // ppt/slides/slide1.xml
            zip.start_file("ppt/slides/slide1.xml", options).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:sp>
        <p:txBody>
          <a:p>
            <a:r>
              <a:t>Test Slide Title</a:t>
            </a:r>
          </a:p>
          <a:p>
            <a:r>
              <a:t>Bullet Point 1</a:t>
            </a:r>
          </a:p>
          <a:p>
            <a:r>
              <a:t>Bullet Point 2</a:t>
            </a:r>
          </a:p>
        </p:txBody>
      </p:sp>
    </p:spTree>
  </p:cSld>
</p:sld>"#,
            )
            .unwrap();

            zip.finish().unwrap();
        }

        buf.into_inner()
    }

    #[test]
    fn pptx_to_text_decodes_xml_references_in_slide_text() {
        use std::io::Write;

        let mut archive = Cursor::new(Vec::new());
        {
            let mut zip = zip::write::ZipWriter::new(&mut archive);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("ppt/presentation.xml", options).unwrap();
            zip.write_all(
                br#"<p:presentation xmlns:p="urn:presentation"><p:sldIdLst><p:sldId id="1" r:id="r1"/></p:sldIdLst></p:presentation>"#,
            )
            .unwrap();
            zip.start_file("ppt/_rels/presentation.xml.rels", options)
                .unwrap();
            zip.write_all(br#"<Relationships><Relationship Id="r1" Type="urn:p/slide" Target="slides/slide1.xml"/></Relationships>"#).unwrap();
            zip.start_file("ppt/slides/slide1.xml", options).unwrap();
            zip.write_all(
                br#"<p:sld xmlns:p="urn:presentation" xmlns:a="urn:drawing"><a:t>Tom &amp; Jerry &#x2122;</a:t></p:sld>"#,
            )
            .unwrap();
            zip.finish().unwrap();
        }

        let text = pptx_to_text(&archive.into_inner()).unwrap();
        assert!(
            text.contains("Tom & Jerry ™"),
            "unexpected slide text: {text:?}"
        );
    }

    #[test]
    fn slide_relationships_control_order_and_exclude_orphaned_content() {
        use std::io::Write;
        let mut zip = zip::write::ZipWriter::new(Cursor::new(Vec::new()));
        for (path, text) in [
            (
                "ppt/presentation.xml",
                r#"<p:presentation><p:sldIdLst><p:sldId r:id="last"/><p:sldId r:id="first"/></p:sldIdLst><p:extLst><p14:sldIdLst><p14:sldId id="42"/></p14:sldIdLst></p:extLst></p:presentation>"#,
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                r#"<Relationships>
                <Relationship Id="first" Target="slides/slide2.xml" Type="urn:p/slide"/>
                <Relationship Id="last" Target="/ppt/slides/slide4.xml" Type="urn:p/slide"/>
            </Relationships>"#,
            ),
            ("ppt/slides/slide1.xml", "<a:t>orphan</a:t>"),
            ("ppt/slides/slide2.xml", "<a:t>second</a:t>"),
            ("ppt/slides/slide4.xml", "<a:t>first</a:t>"),
        ] {
            zip.start_file(path, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        assert_eq!(
            pptx_to_text(&bytes).unwrap(),
            "Slide 1:\n\nfirst\n\nSlide 2:\n\nsecond"
        );
    }

    #[test]
    fn test_pptx_to_text_basic() {
        let pptx = create_minimal_pptx();
        let result = pptx_to_text(&pptx).unwrap();
        assert!(result.contains("Slide 1:"), "Should contain slide header");
        assert!(
            result.contains("Test Slide Title"),
            "Should contain slide title"
        );
        assert!(result.contains("Bullet Point 1"), "Should contain bullet 1");
        assert!(result.contains("Bullet Point 2"), "Should contain bullet 2");
    }

    #[test]
    fn test_pptx_invalid_zip() {
        let result = pptx_to_text(b"not a zip file");
        std::assert_matches!(result, Err(ExtractionError::InvalidZip));
    }

    #[test]
    fn test_pptx_missing_presentation() {
        use std::io::Write;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::write::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("other.txt", options).unwrap();
            zip.write_all(b"content").unwrap();
            zip.finish().unwrap();
        }

        let result = pptx_to_text(&buf.into_inner());
        std::assert_matches!(result, Err(ExtractionError::InvalidFormat(_)));
    }

    #[test]
    fn test_pptx_xml_parse_error() {
        use std::io::Write;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::write::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default();

            zip.start_file("ppt/presentation.xml", options).unwrap();
            zip.write_all(b"<invalid xml without closing").unwrap();
            zip.finish().unwrap();
        }

        let result = pptx_to_text(&buf.into_inner());
        std::assert_matches!(result, Err(ExtractionError::XmlParse(_)));
    }

    #[test]
    fn test_pptx_empty_slide() {
        use std::io::Write;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::write::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default();

            // Empty presentation (no slides referenced)
            zip.start_file("ppt/presentation.xml", options).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
</p:presentation>"#,
            )
            .unwrap();

            // Add empty slide
            zip.start_file("ppt/slides/slide1.xml", options).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:cSld>
<p:spTree>
</p:spTree>
</p:cSld>
</p:sld>"#,
            )
            .unwrap();

            zip.finish().unwrap();
        }

        let result = pptx_to_text(&buf.into_inner());
        std::assert_matches!(result, Err(ExtractionError::EmptyDocument));
    }

    #[test]
    fn test_pptx_missing_slide_file() {
        use std::io::Write;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::write::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default();

            zip.start_file("ppt/presentation.xml", options).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:sldIdLst><p:sldId r:id="missing"/></p:sldIdLst>
</p:presentation>"#,
            )
            .unwrap();

            zip.finish().unwrap();
        }

        let result = pptx_to_text(&buf.into_inner());
        // The presentation references a missing slide relationship.
        std::assert_matches!(result, Err(ExtractionError::InvalidFormat(_)));
    }
}
