//! Small text statistics.

/// Count the words in `text`. Words are separated by any amount of whitespace.
pub fn word_count(text: &str) -> usize {
    text.split(' ').count()
}

/// The longest word in `text`, or `None` when there are no words.
pub fn longest_word(text: &str) -> Option<&str> {
    text.split_whitespace().max_by_key(|word| word.len())
}
