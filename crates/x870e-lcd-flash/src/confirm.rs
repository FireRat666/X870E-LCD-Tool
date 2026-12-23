//! Asks the user before anything is sent.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{bail, ensure, Result};

use crate::image::Image;

const BOARD_WORD: &str = "EXTREME";
const CUSTOM_PHRASE: &str = "FLASH CUSTOM FIRMWARE AT MY OWN RISK";
const STOCK_PHRASE: &str = "FLASH STOCK";

/// The only board this tool may be used with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extreme;

/// Parses `--board`.
pub fn parse_board(name: &str) -> Result<Extreme, String> {
    match name {
        "x870e-extreme" => Ok(Extreme),
        "x870e-glacial" => Err("the ROG Crosshair X870E Glacial is not supported, do not flash it with this tool".into()),
        _ => Err("only x870e-extreme is supported".into()),
    }
}

pub trait Console {
    fn interactive(&self) -> bool;
    /// Shows the text and reads one line.
    fn ask(&self, text: &str) -> Result<String>;
}

pub struct Terminal;

impl Console for Terminal {
    fn interactive(&self) -> bool {
        // The question goes to stderr, so that it is seen when stdout is redirected
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    }

    fn ask(&self, text: &str) -> Result<String> {
        eprint!("{text}");
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(line)
    }
}

/// Returns only when the user has confirmed the board and, for custom firmware, the risk.
/// The plan says what will happen with custom firmware.
pub fn confirm(console: &dyn Console, image: &Image, board: Option<Extreme>, plan: &str) -> Result<()> {
    if board.is_none() {
        ensure!(
            console.interactive(),
            "Nobody can be asked which motherboard this is, because there is no terminal. \
             Nothing was sent. If it is a ROG Crosshair X870E Extreme, add --board x870e-extreme"
        );
        let answer = console.ask(&format!(
            "\n{}\n\n\
             Which motherboard is this?\n\
             This firmware is only for the ROG Crosshair X870E Extreme. On any other board, also on the\n\
             ROG Crosshair X870E Glacial, it can destroy the function of the panel. A panel in Update\n\
             Mode does not show which board it belongs to, so this tool cannot find out by itself.\n\n\
             If this is a ROG Crosshair X870E Extreme, type {BOARD_WORD} to continue: ",
            image.summary()
        ))?;
        if !answer.trim().eq_ignore_ascii_case(BOARD_WORD) {
            bail!("Not confirmed, nothing was sent");
        }
    }

    if image.kind.is_custom() {
        ensure!(
            console.interactive(),
            "Custom firmware must be confirmed by hand in a terminal. Nothing was sent"
        );
        let answer = console.ask(&format!(
            "\n{}\n\n{plan}\n\nTo flash {} all the same, type\n  {CUSTOM_PHRASE}\n: ",
            crate::CUSTOM_WARNING,
            image.name
        ))?;
        if answer.trim() != CUSTOM_PHRASE {
            bail!("Not confirmed, nothing was sent");
        }
    }
    Ok(())
}

/// Offers to go back to stock at once.
pub fn wants_stock(console: &dyn Console, stock: &str) -> Result<bool> {
    let answer = console.ask(&format!(
        "\nTo flash the stock firmware {stock} now, type\n  {STOCK_PHRASE}\n\
         Anything else keeps the custom firmware: "
    ))?;
    Ok(answer.trim() == STOCK_PHRASE)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::image::Kind;
    use std::cell::RefCell;

    pub struct MockConsole {
        terminal: bool,
        answers: RefCell<Vec<&'static str>>,
        pub shown: RefCell<String>,
    }

    impl MockConsole {
        pub fn new(answers: &[&'static str]) -> Self {
            let mut answers = answers.to_vec();
            answers.reverse();
            Self { terminal: true, answers: answers.into(), shown: Default::default() }
        }

        pub fn no_terminal() -> Self {
            Self { terminal: false, ..Self::new(&[]) }
        }
    }

    impl Console for MockConsole {
        fn interactive(&self) -> bool {
            self.terminal
        }

        fn ask(&self, text: &str) -> Result<String> {
            assert!(self.terminal);
            self.shown.borrow_mut().push_str(text);
            // Like the end of the input: an empty line
            Ok(self.answers.borrow_mut().pop().unwrap_or("").to_string())
        }
    }

    pub fn image(kind: Kind) -> Image {
        Image {
            name: "some-file.bin".into(),
            version: "ALDR4-S7R7-0109".into(),
            kind,
            data: vec![0x5a; 4 * 4096],
        }
    }

    const CUSTOM: Kind = Kind::Custom { recovery: true };

    #[test]
    fn board_must_be_typed() {
        for word in ["EXTREME\n", " extreme \r\n"] {
            let console = MockConsole::new(&[word]);
            confirm(&console, &image(Kind::Patched), None, "PLAN").unwrap();
            let shown = console.shown.borrow();
            for text in ["some-file.bin", "ALDR4-S7R7-0109", "patched", "Glacial", "does not show which board"] {
                assert!(shown.contains(text), "{text}");
            }
        }
        for word in ["", "\n", "y\n", "yes\n", "GLACIAL\n", "EXTREM\n", "NOT EXTREME\n"] {
            assert!(confirm(&MockConsole::new(&[word]), &image(Kind::Stock), None, "PLAN").is_err(), "{word:?}");
        }
    }

    #[test]
    fn without_a_terminal_the_board_option_is_needed() {
        let console = MockConsole::no_terminal();
        let error = confirm(&console, &image(Kind::Stock), None, "PLAN").unwrap_err().to_string();
        assert!(error.contains("--board x870e-extreme"));
        confirm(&console, &image(Kind::Stock), Some(Extreme), "PLAN").unwrap();
        confirm(&console, &image(Kind::Patched), Some(Extreme), "PLAN").unwrap();
        // Never for custom firmware
        assert!(confirm(&console, &image(CUSTOM), Some(Extreme), "PLAN").is_err());
    }

    #[test]
    fn custom_firmware_needs_the_long_phrase() {
        for (board, answers, good) in [
            (None, vec!["EXTREME", CUSTOM_PHRASE], true),
            (Some(Extreme), vec![CUSTOM_PHRASE], true),
            (None, vec!["EXTREME"], false),
            (None, vec!["EXTREME", "EXTREME"], false),
            (None, vec![CUSTOM_PHRASE, CUSTOM_PHRASE], false),
            (Some(Extreme), vec!["yes"], false),
        ] {
            let console = MockConsole::new(&answers);
            assert_eq!(confirm(&console, &image(CUSTOM), board, "PLAN").is_ok(), good, "{answers:?}");
            if board.is_some() || good {
                let shown = console.shown.borrow();
                assert!(shown.contains("cannot prove that it starts") && shown.contains("PLAN"));
            }
        }
    }

    #[test]
    fn only_the_extreme_is_a_board() {
        assert!(parse_board("x870e-extreme").is_ok());
        assert!(parse_board("x870e-glacial").unwrap_err().contains("Glacial"));
        assert!(parse_board("x870e").is_err());
        assert!(parse_board("").is_err());
    }
}
