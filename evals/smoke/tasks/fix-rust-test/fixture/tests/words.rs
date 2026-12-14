use textstats::{longest_word, word_count};

#[test]
fn empty_text_has_no_words() {
    assert_eq!(word_count(""), 0);
    assert_eq!(longest_word(""), None);
}

#[test]
fn repeated_and_mixed_whitespace_separates_words_once() {
    assert_eq!(word_count("one  two\tthree\n"), 3);
}

#[test]
fn longest_word_is_found() {
    assert_eq!(longest_word("a quick brownish fox"), Some("brownish"));
}
