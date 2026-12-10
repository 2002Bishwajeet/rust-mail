use std::path::Path;

/// Calls that build a colour from raw numbers.
const COLOUR_CALLS: [&str; 13] = [
    "rgb(",
    "rgba(",
    "hsla(",
    "hsl(",
    "black()",
    "white()",
    "red()",
    "green()",
    "blue()",
    "yellow()",
    "transparent_black()",
    "transparent_white()",
    "opaque_grey(",
];
/// Calls that turn a number into a length; a literal argument is a hard-coded gap or size.
const LENGTH_CALLS: [&str; 2] = ["px(", "rems("];
/// GPUI's fixed-scale gap, padding, margin, sizing and position helpers, as in `.gap_3()`, `.px_2()`, `.w_32()` or `.top_4()`.
const SCALE_HELPERS: [&str; 29] = [
    "gap", "gap_x", "gap_y", "p", "px", "py", "pt", "pb", "pl", "pr", "m", "mx", "my", "mt", "mb", "ml",
    "mr", "w", "h", "size", "min_w", "max_w", "min_h", "max_h", "top", "bottom", "left", "right", "inset",
];
/// GPUI's corner-radius helpers, as in `.rounded_md()` or `.rounded_t_lg()`; they bypass `theme.radius`.
const RADIUS_HELPERS: [&str; 9] = [
    "rounded",
    "rounded_t",
    "rounded_b",
    "rounded_l",
    "rounded_r",
    "rounded_tl",
    "rounded_tr",
    "rounded_bl",
    "rounded_br",
];
const RADIUS_SIZES: [&str; 7] = ["xs", "sm", "md", "lg", "xl", "2xl", "3xl"];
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

/// The colour, pixel, spacing-scale, radius and text-scale literals in `source`, as `(line number, line)`. Comments are skipped.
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
        || has_radius_helper(line)
}

fn has_radius_helper(line: &str) -> bool {
    line.contains(".rounded()")
        || RADIUS_HELPERS.iter().any(|helper| {
            RADIUS_SIZES
                .iter()
                .any(|size| line.contains(&format!(".{helper}_{size}()")))
        })
}

/// A call such as `.gap_3()`, `.p_0p5()`, `.w_32()` or `.text_sm()`. Zero (`.min_w_0()`) and
/// fractions of the parent (`.max_w_2_3()`) are not pixel lengths.
fn has_scale_helper(line: &str) -> bool {
    TEXT_HELPERS.iter().any(|helper| line.contains(helper))
        || SCALE_HELPERS.iter().any(|helper| {
            line.match_indices(&format!(".{helper}_")).any(|(start, call)| {
                line[start + call.len()..]
                    .split_once("()")
                    .is_some_and(|(step, _)| {
                        step.starts_with(|c: char| c.is_ascii_digit()) && step != "0" && !step.contains('_')
                    })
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
fn sizing_scale_helpers_are_found() {
    let code = ".w_32()\n.h_40()\n.size_2()\n.min_w_8()\n.max_w_96()\n.min_h_0p5()\n.max_h_64()";
    assert_eq!(findings(code).len(), 7);
}

#[test]
fn gpui_colour_constructors_are_found() {
    let code =
        "red()\nblue()\ngreen()\nyellow()\nopaque_grey(0.5, 1.)\ntransparent_white()\ntransparent_black()";
    assert_eq!(findings(code).len(), 7);
}

#[test]
fn position_scale_helpers_are_found() {
    let code = ".top_2()\n.bottom_4()\n.left_1()\n.right_0p5()\n.inset_3()";
    assert_eq!(findings(code).len(), 5);
}

#[test]
fn fixed_radius_helpers_are_found() {
    let code = ".rounded()\n.rounded_sm()\n.rounded_md()\n.rounded_lg()\n.rounded_xl()\n.rounded_t_md()\n.rounded_br_2xl()";
    assert_eq!(findings(code).len(), 7);
}

#[test]
fn zero_full_and_theme_positions_and_radii_pass() {
    let code = ".top_0()\n.inset_0()\n.left_1_2()\n.top(space.md)\n.rounded(theme.radius)\n.rounded_full()\n.rounded_none()\n.rounded_t(theme.radius)";
    assert_eq!(findings(code), Vec::new());
}

#[test]
fn zero_and_fractional_sizes_pass() {
    assert_eq!(
        findings(".min_w_0()\n.min_h_0()\n.max_w_2_3()\n.w_1_2()\n.size_full()\n.h_auto()"),
        Vec::new()
    );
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
