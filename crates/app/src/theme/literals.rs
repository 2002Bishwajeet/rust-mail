use std::path::Path;

/// Calls that build a colour from raw numbers.
const COLOUR_CALLS: [&str; 6] = ["rgb(", "rgba(", "hsla(", "hsl(", "black()", "white()"];
/// Calls that turn a number into a length; a literal argument is a hard-coded gap or size.
const LENGTH_CALLS: [&str; 2] = ["px(", "rems("];
/// GPUI's fixed-scale gap, padding and margin helpers, as in `.gap_3()` or `.px_2()`.
const SPACING_HELPERS: [&str; 17] = [
    "gap", "gap_x", "gap_y", "p", "px", "py", "pt", "pb", "pl", "pr", "m", "mx", "my", "mt", "mb", "ml", "mr",
];
/// GPUI's fixed-scale text sizes, which bypass the theme's type scale.
const TEXT_HELPERS: [&str; 7] = [
    ".text_xs()",
    ".text_sm()",
    ".text_base()",
    ".text_lg()",
    ".text_xl()",
    ".text_2xl()",
    ".text_3xl()",
];

/// The colour, pixel, spacing-scale and text-scale literals in `source`, as `(line number, line)`. Comments are skipped.
fn findings(source: &str) -> Vec<(usize, String)> {
    source
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with("//"))
        .filter(|(_, line)| has_literal(line))
        .map(|(index, line)| (index + 1, line.trim().to_string()))
        .collect()
}

fn has_literal(line: &str) -> bool {
    COLOUR_CALLS.iter().any(|call| calls(line, call).next().is_some())
        || LENGTH_CALLS.iter().any(|call| {
            calls(line, call)
                .any(|argument| argument.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.'))
        })
        || has_hex_colour(line)
        || has_scale_helper(line)
}

/// A call such as `.gap_3()`, `.p_0p5()` or `.text_sm()`.
fn has_scale_helper(line: &str) -> bool {
    TEXT_HELPERS.iter().any(|helper| line.contains(helper))
        || SPACING_HELPERS.iter().any(|helper| {
            line.match_indices(&format!(".{helper}_")).any(|(start, call)| {
                line[start + call.len()..]
                    .split_once("()")
                    .is_some_and(|(step, _)| step.starts_with(|c: char| c.is_ascii_digit()))
            })
        })
}

/// What follows each call of the function `name` (ending in `(`) that is not part of a longer identifier.
fn calls<'a>(line: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> {
    line.match_indices(name).filter_map(move |(start, _)| {
        let identifier_before = line[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        (!identifier_before).then(|| line[start + name.len()..].trim_start())
    })
}

/// A string literal holding `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`.
fn has_hex_colour(line: &str) -> bool {
    line.match_indices("\"#").any(|(start, _)| {
        let rest = &line[start + 2..];
        let digits = rest.chars().take_while(char::is_ascii_hexdigit).count();
        matches!(digits, 3 | 4 | 6 | 8) && rest[digits..].starts_with('"')
    })
}

fn rust_files(directory: &Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(directory).expect("read the source directory") {
        let path = entry.expect("read a directory entry").path();
        if path.is_dir() {
            rust_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

#[test]
fn app_code_outside_the_theme_has_no_colour_or_pixel_literals() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let theme = source.join("theme");
    let mut files = Vec::new();
    rust_files(&source, &mut files);
    let offenders: Vec<String> = files
        .iter()
        .filter(|path| !path.starts_with(&theme))
        .flat_map(|path| {
            let code = std::fs::read_to_string(path).expect("read a source file");
            findings(&code)
                .into_iter()
                .map(move |(line, text)| format!("{}:{line}: {text}", path.display()))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "move these into crates/app/src/theme:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn pixel_and_rem_literals_are_found() {
    assert_eq!(findings("div().gap(px(12.))\n.top(rems(0.5))").len(), 2);
}

#[test]
fn raw_colours_are_found() {
    let code =
        "rgb(0xffffff)\nrgba(0x00000080)\nhsla(0.6, 0.1, 0.5, 1.)\nlet ink = \"#ff8800\";\n.bg(white())";
    assert_eq!(findings(code).len(), 5);
}

#[test]
fn spacing_and_text_scale_helpers_are_found() {
    let code = ".px_2()\n.gap_3()\n.p_0p5()\n.mt_4()\n.gap_x_1()\n.text_sm()";
    assert_eq!(findings(code).len(), 6);
}

#[test]
fn theme_lengths_and_computed_lengths_pass() {
    let code = "size(px(width), px(height))\n.px(space.md)\n.gap(space.sm)\n.text_role(TextRole::List)\n.text_color(theme.foreground)\n.p_full()\n.bg(cx.theme().primary)";
    assert_eq!(findings(code), Vec::new());
}

#[test]
fn comments_and_issue_numbers_pass() {
    assert_eq!(
        findings("// px(12.) was the old gap\nlet issue = \"#18\";"),
        Vec::new()
    );
}
