//! Command-line options: `--flag`, `--name value`, and everything else.

pub struct Args(Vec<String>);

impl Args {
    pub fn new(arguments: Vec<String>) -> Self {
        Self(arguments)
    }

    /// Takes a flag out of the list and says whether it was there.
    pub fn flag(&mut self, name: &str) -> bool {
        let before = self.0.len();
        self.0.retain(|a| a != name);
        self.0.len() < before
    }

    /// Takes the first word out of the list if it is this one.
    pub fn first_is(&mut self, word: &str) -> bool {
        let is = self.0.first().is_some_and(|first| first == word);
        if is {
            self.0.remove(0);
        }
        is
    }

    /// Takes an option and its value out of the list.
    pub fn value(&mut self, name: &str) -> Result<Option<String>, String> {
        let Some(at) = self.0.iter().position(|a| a == name) else { return Ok(None) };
        if at + 1 >= self.0.len() {
            return Err(format!("{name} needs a value"));
        }
        self.0.remove(at);
        Ok(Some(self.0.remove(at)))
    }

    pub fn number(&mut self, name: &str) -> Result<Option<usize>, String> {
        self.value(name)?.map(|v| v.replace([',', '_'], "").parse().map_err(|_| format!("{name} needs a number, not '{v}'"))).transpose()
    }

    /// The remaining words, none of which may look like an option.
    fn words(self) -> Result<Vec<String>, String> {
        match self.0.iter().find(|a| a.starts_with("--") || a.as_str() == "-n") {
            Some(unknown) => Err(format!("unknown option {unknown}")),
            None => Ok(self.0),
        }
    }

    pub fn text(self) -> Result<String, String> {
        Ok(self.words()?.join(" "))
    }

    pub fn none_left(self) -> Result<(), String> {
        match self.words()?.first() {
            Some(extra) => Err(format!("unexpected '{extra}'")),
            None => Ok(()),
        }
    }

    /// Drives such as `C`, `c:` or `C:\`, returned as `C:\`.
    pub fn drives(self) -> Result<Vec<String>, String> {
        self.words()?
            .into_iter()
            .map(|word| match word.trim_end_matches(['\\', ':']) {
                letter if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() => Ok(format!("{}:\\", letter.to_uppercase())),
                _ if word.starts_with(r"\\") || word.contains(":\\") => Ok(format!("{}\\", word.trim_end_matches('\\'))),
                _ => Err(format!("'{word}' is not a drive; write C: or D:")),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Args {
        Args::new(text.split_whitespace().map(String::from).collect())
    }

    #[test]
    fn options_and_words() {
        let mut a = args("annual -n 5 report --sort size --reverse");
        assert_eq!(a.number("-n").unwrap(), Some(5));
        assert_eq!(a.value("--sort").unwrap().as_deref(), Some("size"));
        assert!(a.flag("--reverse") && !a.flag("--reverse"));
        assert_eq!(a.text().unwrap(), "annual report");
        let mut b = args("live --idle 3");
        assert!(!b.first_is("--idle") && b.first_is("live") && b.first_is("--idle"));
        assert!(args("x --nonsense").text().is_err());
        assert!(args("x -n").number("-n").is_err());
        assert!(args("-n five").number("-n").is_err());
        assert_eq!(args("-n 1,000").number("-n").unwrap(), Some(1000));
    }

    #[test]
    fn drive_names() {
        assert_eq!(args("c D: E:\\ C:\\mnt\\data").drives().unwrap(), ["C:\\", "D:\\", "E:\\", "C:\\mnt\\data\\"]);
        assert!(args("photos").drives().is_err());
    }
}
