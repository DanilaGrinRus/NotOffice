//! Character data of an XML element. quick-xml reports `&amp;` and `&#1071;`
//! as separate events, so every text reader must accept both kinds.
use quick_xml::events::Event;

/// Decoded text of a `Text` or `GeneralRef` event, `None` for any other event.
/// Unknown entities are an error: dropping one would silently change the text.
pub(crate) fn text_part(event: &Event<'_>) -> Option<Result<String, String>> {
    match event {
        Event::Text(text) => Some(
            text.decode()
                .map(|text| text.into_owned())
                .map_err(|error| error.to_string()),
        ),
        Event::GeneralRef(reference) => Some(match reference.resolve_char_ref() {
            Ok(Some(character)) => Ok(character.to_string()),
            Ok(None) => reference
                .decode()
                .map_err(|error| error.to_string())
                .and_then(|name| {
                    quick_xml::escape::resolve_predefined_entity(&name)
                        .map(str::to_owned)
                        .ok_or_else(|| format!("unknown XML entity &{name};"))
                }),
            Err(error) => Err(error.to_string()),
        }),
        _ => None,
    }
}
