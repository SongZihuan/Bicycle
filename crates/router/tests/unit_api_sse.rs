
use bicycle_protocol::openai::Stop;
use bicycle_router::api::sse::*;

#[test]
fn stop_buffer_holds_back_partial_sequences() {
    let stop = Stop::One("END".into());
    let mut buffer = StopBuffer::new(Some(&stop));
    assert_eq!(buffer.push("hello E"), ("hello".to_owned(), false));
    assert_eq!(buffer.push("ND"), (" ".to_owned(), true));
}

#[test]
fn stop_buffer_flushes_tail_when_generation_ends() {
    let stop = Stop::Many(vec!["STOP".into(), "HALT".into()]);
    let mut buffer = StopBuffer::new(Some(&stop));
    assert_eq!(buffer.push("abc"), (String::new(), false));
    assert_eq!(buffer.flush(), "abc");
}

#[test]
fn stop_buffer_without_stop_passes_everything() {
    let mut buffer = StopBuffer::new(None);
    assert_eq!(buffer.push("abc"), ("abc".to_owned(), false));
}

#[test]
fn stop_buffer_respects_utf8_boundaries() {
    let stop = Stop::One("END".into());
    let mut buffer = StopBuffer::new(Some(&stop));
    assert_eq!(buffer.push("你"), ("你".to_owned(), false));
}
