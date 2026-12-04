//! LaTeX symbol, operator, accent, and script lookup tables.

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SymbolKind {
    Plain,
    Spaced,
    DisplayLimit,
}

pub(super) fn lookup_symbol(cmd: &str) -> Option<(&'static str, SymbolKind)> {
    use SymbolKind::{DisplayLimit, Plain, Spaced};
    Some(match cmd {
        // Greek letters
        "alpha" => ("α", Plain),
        "beta" => ("β", Plain),
        "gamma" => ("γ", Plain),
        "delta" => ("δ", Plain),
        "epsilon" => ("ϵ", Plain),
        "varepsilon" => ("ε", Plain),
        "zeta" => ("ζ", Plain),
        "eta" => ("η", Plain),
        "theta" => ("θ", Plain),
        "vartheta" => ("ϑ", Plain),
        "iota" => ("ι", Plain),
        "kappa" => ("κ", Plain),
        "varkappa" => ("ϰ", Plain),
        "lambda" => ("λ", Plain),
        "mu" => ("μ", Plain),
        "nu" => ("ν", Plain),
        "xi" => ("ξ", Plain),
        "pi" => ("π", Plain),
        "varpi" => ("ϖ", Plain),
        "rho" => ("ρ", Plain),
        "varrho" => ("ϱ", Plain),
        "sigma" => ("σ", Plain),
        "varsigma" => ("ς", Plain),
        "tau" => ("τ", Plain),
        "upsilon" => ("υ", Plain),
        "phi" => ("ϕ", Plain),
        "varphi" => ("φ", Plain),
        "chi" => ("χ", Plain),
        "psi" => ("ψ", Plain),
        "omega" => ("ω", Plain),
        "Gamma" => ("Γ", Plain),
        "Delta" => ("Δ", Plain),
        "Theta" => ("Θ", Plain),
        "Lambda" => ("Λ", Plain),
        "Xi" => ("Ξ", Plain),
        "Pi" => ("Π", Plain),
        "Sigma" => ("Σ", Plain),
        "Upsilon" => ("Υ", Plain),
        "Phi" => ("Φ", Plain),
        "Psi" => ("Ψ", Plain),
        "Omega" => ("Ω", Plain),
        // Binary operators
        "pm" => ("±", Plain),
        "mp" => ("∓", Plain),
        "times" => ("×", Spaced),
        "div" => ("÷", Plain),
        "cdot" => ("·", Spaced),
        "ast" => ("∗", Plain),
        "star" => ("⋆", Plain),
        "circ" => ("∘", Plain),
        "bullet" => ("•", Plain),
        "oplus" => ("⊕", Plain),
        "ominus" => ("⊖", Plain),
        "otimes" => ("⊗", Plain),
        "oslash" => ("⊘", Plain),
        "odot" => ("⊙", Plain),
        "bigcirc" => ("○", Plain),
        "dagger" => ("†", Plain),
        "ddagger" => ("‡", Plain),
        "amalg" => ("⨿", Plain),
        "uplus" => ("⊎", Plain),
        "sqcap" => ("⊓", Plain),
        "sqcup" => ("⊔", Plain),
        "bowtie" | "Join" => ("⋈", Spaced),
        "ltimes" => ("⋉", Spaced),
        "rtimes" => ("⋊", Spaced),
        "leftouterjoin" => ("⟕", Spaced),
        "rightouterjoin" => ("⟖", Spaced),
        "fullouterjoin" => ("⟗", Spaced),
        "triangleleft" => ("◁", Spaced),
        "triangleright" => ("▷", Spaced),
        "wr" => ("≀", Plain),
        "cap" => ("∩", Plain),
        "cup" => ("∪", Plain),
        "setminus" => ("∖", Plain),
        // Display-limit large operators
        "bigcap" => ("⋂", DisplayLimit),
        "bigcup" => ("⋃", DisplayLimit),
        "bigwedge" => ("⋀", DisplayLimit),
        "bigvee" => ("⋁", DisplayLimit),
        "bigsqcup" => ("⨆", DisplayLimit),
        "biguplus" => ("⨄", DisplayLimit),
        "bigoplus" => ("⨁", DisplayLimit),
        "bigotimes" => ("⨂", DisplayLimit),
        "bigodot" => ("⨀", DisplayLimit),
        "int" => ("∫", DisplayLimit),
        "iint" => ("∬", DisplayLimit),
        "iiint" => ("∭", DisplayLimit),
        "oint" => ("∮", DisplayLimit),
        "sum" => ("∑", DisplayLimit),
        "prod" => ("∏", DisplayLimit),
        "coprod" => ("∐", DisplayLimit),
        // Relations & arrows
        "in" => ("∈", Spaced),
        "notin" => ("∉", Spaced),
        "ni" => ("∋", Spaced),
        "subset" => ("⊂", Spaced),
        "supset" => ("⊃", Spaced),
        "subseteq" => ("⊆", Spaced),
        "supseteq" => ("⊇", Spaced),
        "sqsubset" => ("⊏", Spaced),
        "sqsupset" => ("⊐", Spaced),
        "sqsubseteq" => ("⊑", Spaced),
        "sqsupseteq" => ("⊒", Spaced),
        "prec" => ("≺", Spaced),
        "preceq" => ("≼", Spaced),
        "succ" => ("≻", Spaced),
        "succeq" => ("≽", Spaced),
        "ll" => ("≪", Spaced),
        "gg" => ("≫", Spaced),
        "le" | "leq" | "leqslant" => ("≤", Spaced),
        "ge" | "geq" | "geqslant" => ("≥", Spaced),
        "ne" | "neq" => ("≠", Spaced),
        "equiv" => ("≡", Spaced),
        "approx" => ("≈", Spaced),
        "sim" => ("∼", Spaced),
        "simeq" => ("≃", Spaced),
        "cong" => ("≅", Spaced),
        "asymp" => ("≍", Spaced),
        "doteq" => ("≐", Spaced),
        "propto" => ("∝", Spaced),
        "parallel" => ("∥", Spaced),
        "perp" => ("⊥", Spaced),
        "bot" => ("⊥", Plain),
        "mid" => ("∣", Spaced),
        "vdash" => ("⊢", Spaced),
        "dashv" => ("⊣", Spaced),
        "models" => ("⊨", Spaced),
        "Vdash" => ("⊩", Spaced),
        "Vvdash" => ("⊪", Spaced),
        "nvdash" => ("⊬", Spaced),
        "nvDash" => ("⊭", Spaced),
        "forall" => ("∀", Plain),
        "exists" => ("∃", Plain),
        "nexists" => ("∄", Plain),
        "neg" => ("¬", Plain),
        "land" | "wedge" => ("∧", Plain),
        "lor" | "vee" => ("∨", Plain),
        "to" | "rightarrow" | "longrightarrow" => ("→", Spaced),
        "leftarrow" | "longleftarrow" | "gets" => ("←", Spaced),
        "leftrightarrow" | "longleftrightarrow" => ("↔", Spaced),
        "hookleftarrow" => ("↩", Spaced),
        "hookrightarrow" => ("↪", Spaced),
        "twoheadleftarrow" => ("↞", Spaced),
        "twoheadrightarrow" => ("↠", Spaced),
        "leftharpoonup" => ("↼", Spaced),
        "leftharpoondown" => ("↽", Spaced),
        "rightharpoonup" => ("⇀", Spaced),
        "rightharpoondown" => ("⇁", Spaced),
        "rightleftharpoons" => ("⇌", Spaced),
        "leftrightharpoons" => ("⇋", Spaced),
        "nearrow" => ("↗", Spaced),
        "searrow" => ("↘", Spaced),
        "swarrow" => ("↙", Spaced),
        "nwarrow" => ("↖", Spaced),
        "rightsquigarrow" | "leadsto" => ("⇝", Spaced),
        "Rightarrow" | "Longrightarrow" | "implies" => ("⇒", Spaced),
        "Leftarrow" | "Longleftarrow" => ("⇐", Spaced),
        "Leftrightarrow" | "Longleftrightarrow" | "iff" => ("⇔", Spaced),
        "mapsto" | "longmapsto" => ("↦", Spaced),
        "uparrow" => ("↑", Spaced),
        "downarrow" => ("↓", Spaced),
        // Miscellaneous symbols & delimiters
        "partial" => ("∂", Plain),
        "nabla" => ("∇", Plain),
        "infty" => ("∞", Plain),
        "emptyset" | "varnothing" => ("∅", Plain),
        "angle" => ("∠", Plain),
        "therefore" => ("∴", Plain),
        "because" => ("∵", Plain),
        "aleph" => ("ℵ", Plain),
        "beth" => ("ℶ", Plain),
        "gimel" => ("ℷ", Plain),
        "daleth" => ("ℸ", Plain),
        "top" => ("⊤", Plain),
        "triangle" => ("△", Plain),
        "square" => ("□", Plain),
        "lozenge" => ("◊", Plain),
        "checkmark" => ("✓", Plain),
        "complement" => ("∁", Plain),
        "wp" => ("℘", Plain),
        "prime" => ("′", Plain),
        "ldots" | "dots" => ("…", Plain),
        "cdots" => ("⋯", Plain),
        "vdots" => ("⋮", Plain),
        "ddots" => ("⋱", Plain),
        "ell" => ("ℓ", Plain),
        "hbar" => ("ℏ", Plain),
        "Im" => ("ℑ", Plain),
        "Re" => ("ℜ", Plain),
        "langle" => ("⟨", Plain),
        "rangle" => ("⟩", Plain),
        "vert" | "lvert" | "rvert" => ("|", Plain),
        "Vert" | "lVert" | "rVert" => ("‖", Plain),
        "lbrace" => ("{", Plain),
        "rbrace" => ("}", Plain),
        "backslash" => ("\\", Plain),
        "lfloor" => ("⌊", Plain),
        "rfloor" => ("⌋", Plain),
        "lceil" => ("⌈", Plain),
        "rceil" => ("⌉", Plain),
        "colon" => (":", Plain),
        _ => return None,
    })
}

pub(super) fn is_named_operator(cmd: &str) -> bool {
    matches!(
        cmd,
        "arccos" | "arcsin" | "arctan" | "arg" | "cos" | "cosh" | "cot" | "coth" | "csc" | "deg"
            | "det" | "dim" | "exp" | "gcd" | "hom" | "inf" | "ker" | "lg" | "lim" | "liminf"
            | "limsup" | "ln" | "log" | "max" | "min" | "Pr" | "sec" | "sin" | "sinh" | "sup"
            | "tan" | "tanh"
    )
}

pub(super) fn is_limit_operator(cmd: &str) -> bool {
    matches!(
        cmd,
        "argmax" | "argmin" | "inf" | "injlim" | "lim" | "liminf" | "limsup" | "max" | "min"
            | "projlim" | "sup"
    )
}

pub(super) fn lookup_negated(sym: &str) -> Option<&'static str> {
    Some(match sym {
        "<" => "≮",
        ">" => "≯",
        "=" => "≠",
        "∈" => "∉",
        "∋" => "∌",
        "∣" => "∤",
        "∥" => "∦",
        "∼" => "≁",
        "≃" => "≄",
        "≅" => "≇",
        "≈" => "≉",
        "≡" => "≢",
        "≤" => "≰",
        "≥" => "≱",
        "≺" => "⊀",
        "≻" => "⊁",
        "⊂" => "⊄",
        "⊃" => "⊅",
        "⊆" => "⊈",
        "⊇" => "⊉",
        "⊢" => "⊬",
        "⊨" => "⊭",
        "↔" => "↮",
        "←" => "↚",
        "→" => "↛",
        "⇒" => "⇏",
        "⇐" => "⇍",
        "⇔" => "⇎",
        "≼" => "⋠",
        "≽" => "⋡",
        _ => return None,
    })
}

pub(super) fn lookup_blackboard(ch: char) -> Option<char> {
    Some(match ch {
        'C' => 'ℂ',
        'H' => 'ℍ',
        'N' => 'ℕ',
        'P' => 'ℙ',
        'Q' => 'ℚ',
        'R' => 'ℝ',
        'Z' => 'ℤ',
        _ => return None,
    })
}

pub(super) fn lookup_superscript(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '⁰',
        '1' => '¹',
        '2' => '²',
        '3' => '³',
        '4' => '⁴',
        '5' => '⁵',
        '6' => '⁶',
        '7' => '⁷',
        '8' => '⁸',
        '9' => '⁹',
        '+' => '⁺',
        '-' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'f' => 'ᶠ',
        'g' => 'ᵍ',
        'h' => 'ʰ',
        'i' => 'ⁱ',
        'j' => 'ʲ',
        'k' => 'ᵏ',
        'l' => 'ˡ',
        'm' => 'ᵐ',
        'n' => 'ⁿ',
        'o' => 'ᵒ',
        'p' => 'ᵖ',
        'r' => 'ʳ',
        's' => 'ˢ',
        't' => 'ᵗ',
        'u' => 'ᵘ',
        'v' => 'ᵛ',
        'w' => 'ʷ',
        'x' => 'ˣ',
        'y' => 'ʸ',
        'z' => 'ᶻ',
        _ => return None,
    })
}

pub(super) fn lookup_subscript(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '₀',
        '1' => '₁',
        '2' => '₂',
        '3' => '₃',
        '4' => '₄',
        '5' => '₅',
        '6' => '₆',
        '7' => '₇',
        '8' => '₈',
        '9' => '₉',
        '+' => '₊',
        '-' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        _ => return None,
    })
}

pub(super) fn lookup_accent(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "acute" => "\u{0301}",
        "bar" | "overline" => "\u{0305}",
        "breve" => "\u{0306}",
        "check" => "\u{030C}",
        "ddot" => "\u{0308}",
        "dot" => "\u{0307}",
        "grave" => "\u{0300}",
        "hat" | "widehat" => "\u{0302}",
        "mathring" => "\u{030A}",
        "overleftarrow" => "\u{20D6}",
        "overleftrightarrow" => "\u{20E1}",
        "overrightarrow" | "vec" => "\u{20D7}",
        "tilde" | "widetilde" => "\u{0303}",
        "underline" => "\u{0332}",
        _ => return None,
    })
}

pub(super) fn is_spacing_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "," | ":" | ";" | " " | ">" | "enspace" | "enskip" | "medspace" | "quad" | "qquad"
            | "thickspace" | "thinspace"
    )
}

pub(super) fn is_negative_spacing_command(cmd: &str) -> bool {
    matches!(cmd, "!" | "negmedspace" | "negthickspace" | "negthinspace")
}

pub(super) fn is_font_switch_command(cmd: &str) -> bool {
    matches!(cmd, "bf" | "cal" | "it" | "rm" | "sf" | "sl" | "tt")
}

pub(super) fn is_ignored_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "displaystyle" | "limits" | "nolimits" | "scriptstyle" | "scriptscriptstyle" | "textstyle"
    )
}

pub(super) fn is_size_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "big" | "Big" | "bigg" | "Bigg" | "bigl" | "Bigl" | "biggl" | "Biggl" | "bigr" | "Bigr"
            | "biggr" | "Biggr"
    )
}

pub(super) fn is_plain_wrapper(cmd: &str) -> bool {
    matches!(
        cmd,
        "emph" | "mathcal" | "mathbf" | "mathfrak" | "mathit" | "mathrm" | "mathnormal"
            | "mathscr" | "mathsf" | "mathtt" | "mathup" | "mbox" | "overbrace" | "pmb" | "smash"
            | "substack" | "text" | "textbf" | "textit" | "textmd" | "textnormal" | "textrm"
            | "textsc" | "textsf" | "textsl" | "texttt" | "textup" | "underbrace" | "bm"
            | "boldsymbol"
    )
}
