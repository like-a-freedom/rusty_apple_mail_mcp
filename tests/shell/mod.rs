//! Shell-line parsing shared by tests that execute documented commands.

/// Split a documented shell line into arguments, honouring double quotes so a
/// quoted value with spaces stays one argument.
pub fn shell_arguments(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut started = false;
    for character in line.chars() {
        match character {
            '"' => in_quotes = !in_quotes,
            character if character.is_whitespace() && !in_quotes => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            character => {
                started = true;
                current.push(character);
            }
        }
    }
    if started {
        tokens.push(current);
    }
    tokens
}
