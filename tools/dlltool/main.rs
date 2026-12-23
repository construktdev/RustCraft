//! Minimaler Ersatz fuer `dlltool` auf `x86_64-pc-windows-gnu`.
//!
//! rustc ruft fuer `raw-dylib`-Importe ein `dlltool` auf. Das mit rustup
//! ausgelieferte Programm benoetigt dafuer einen externen Assembler, der ohne
//! MinGW-Installation fehlt. Dieses Programm schreibt die benoetigten
//! COFF-Objekte direkt und kommt ohne weitere Werkzeuge aus.
//!
//! Unterstuetzt genau die Aufrufform von rustc:
//! `dlltool -d <def> -D <dll> -l <lib> -m i386:x86-64 -f --64
//!  --no-leading-underscore --temp-prefix <prefix>`

use std::{env, fs, process::ExitCode};

const MACHINE_AMD64: u16 = 0x8664;
const REL_ADDR32NB: u16 = 3;
const REL_REL32: u16 = 4;

const SEC_TEXT: u32 = 0x6000_0020;
const SEC_DATA: u32 = 0xC000_0040;
const ALIGN_2: u32 = 0x0020_0000;
const ALIGN_4: u32 = 0x0030_0000;
const ALIGN_8: u32 = 0x0040_0000;

struct Reloc {
    offset: u32,
    symbol: u32,
    kind: u16,
}

struct Section {
    name: &'static str,
    data: Vec<u8>,
    relocs: Vec<Reloc>,
    flags: u32,
}

struct Symbol {
    name: String,
    /// 1-basierter Abschnittsindex, 0 = extern/undefiniert.
    section: i16,
    global: bool,
    function: bool,
}

struct Import {
    name: String,
    ordinal: Option<u16>,
    by_ordinal: bool,
    data: bool,
}

fn section(name: &'static str, data: Vec<u8>, flags: u32, relocs: Vec<Reloc>) -> Section {
    Section { name, data, relocs, flags }
}

fn symbol(name: impl Into<String>, section: i16, global: bool, function: bool) -> Symbol {
    Symbol { name: name.into(), section, global, function }
}

fn coff(sections: &[Section], symbols: &[Symbol]) -> Vec<u8> {
    let header_len = 20 + 40 * sections.len();
    let mut body = Vec::new();
    let mut headers = Vec::new();
    for s in sections {
        let raw_ptr = if s.data.is_empty() { 0 } else { header_len + body.len() };
        body.extend_from_slice(&s.data);
        while body.len() % 4 != 0 {
            body.push(0);
        }
        let reloc_ptr = if s.relocs.is_empty() { 0 } else { header_len + body.len() };
        for r in &s.relocs {
            body.extend_from_slice(&r.offset.to_le_bytes());
            body.extend_from_slice(&r.symbol.to_le_bytes());
            body.extend_from_slice(&r.kind.to_le_bytes());
        }
        while body.len() % 4 != 0 {
            body.push(0);
        }
        let mut name = [0u8; 8];
        name[..s.name.len()].copy_from_slice(s.name.as_bytes());
        headers.extend_from_slice(&name);
        headers.extend_from_slice(&[0; 8]);
        headers.extend_from_slice(&(s.data.len() as u32).to_le_bytes());
        headers.extend_from_slice(&(raw_ptr as u32).to_le_bytes());
        headers.extend_from_slice(&(reloc_ptr as u32).to_le_bytes());
        headers.extend_from_slice(&0u32.to_le_bytes());
        headers.extend_from_slice(&(s.relocs.len() as u16).to_le_bytes());
        headers.extend_from_slice(&0u16.to_le_bytes());
        headers.extend_from_slice(&s.flags.to_le_bytes());
    }

    let mut strings: Vec<u8> = Vec::new();
    let mut table = Vec::new();
    for s in symbols {
        if s.name.len() <= 8 {
            let mut name = [0u8; 8];
            name[..s.name.len()].copy_from_slice(s.name.as_bytes());
            table.extend_from_slice(&name);
        } else {
            table.extend_from_slice(&0u32.to_le_bytes());
            table.extend_from_slice(&((strings.len() + 4) as u32).to_le_bytes());
            strings.extend_from_slice(s.name.as_bytes());
            strings.push(0);
        }
        table.extend_from_slice(&0u32.to_le_bytes());
        table.extend_from_slice(&s.section.to_le_bytes());
        table.extend_from_slice(&(if s.function { 0x20u16 } else { 0 }).to_le_bytes());
        table.push(if s.global { 2 } else { 3 });
        table.push(0);
    }

    let mut out = Vec::new();
    out.extend_from_slice(&MACHINE_AMD64.to_le_bytes());
    out.extend_from_slice(&(sections.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((header_len + body.len()) as u32).to_le_bytes());
    out.extend_from_slice(&(symbols.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(&body);
    out.extend_from_slice(&table);
    out.extend_from_slice(&((strings.len() + 4) as u32).to_le_bytes());
    out.extend_from_slice(&strings);
    out
}

/// Kopfobjekt: der Import-Verzeichniseintrag der DLL.
fn head_object(head: &str, iname: &str) -> Vec<u8> {
    let relocs = vec![
        Reloc { offset: 0, symbol: 0, kind: REL_ADDR32NB },
        Reloc { offset: 12, symbol: 3, kind: REL_ADDR32NB },
        Reloc { offset: 16, symbol: 1, kind: REL_ADDR32NB },
    ];
    coff(
        &[
            section(".idata$2", vec![0; 20], SEC_DATA | ALIGN_4, relocs),
            section(".idata$5", vec![], SEC_DATA | ALIGN_8, vec![]),
            section(".idata$4", vec![], SEC_DATA | ALIGN_8, vec![]),
        ],
        &[
            symbol(".idata$4", 3, false, false),
            symbol(".idata$5", 2, false, false),
            symbol(head, 1, true, false),
            symbol(iname, 0, true, false),
        ],
    )
}

/// Endobjekt: Nullterminierung der Tabellen und der DLL-Name.
fn tail_object(iname: &str, dll: &str) -> Vec<u8> {
    let mut name = dll.as_bytes().to_vec();
    name.push(0);
    if name.len() % 2 != 0 {
        name.push(0);
    }
    coff(
        &[
            section(".idata$4", vec![0; 8], SEC_DATA | ALIGN_8, vec![]),
            section(".idata$5", vec![0; 8], SEC_DATA | ALIGN_8, vec![]),
            section(".idata$7", name, SEC_DATA | ALIGN_4, vec![]),
        ],
        &[symbol(iname, 3, true, false)],
    )
}

fn import_object(import: &Import, head: &str) -> Vec<u8> {
    let imp = format!("__imp_{}", import.name);
    let mut hint_name = import.ordinal.unwrap_or(0).to_le_bytes().to_vec();
    hint_name.extend_from_slice(import.name.as_bytes());
    hint_name.push(0);
    if hint_name.len() % 2 != 0 {
        hint_name.push(0);
    }
    let (thunk, thunk_relocs): (Vec<u8>, fn() -> Vec<Reloc>) = if import.by_ordinal {
        let value = (1u64 << 63) | u64::from(import.ordinal.unwrap_or(0));
        (value.to_le_bytes().to_vec(), Vec::new)
    } else {
        (vec![0; 8], || vec![Reloc { offset: 0, symbol: 0, kind: REL_ADDR32NB }])
    };
    let text = if import.data { vec![] } else { vec![0xFF, 0x25, 0, 0, 0, 0, 0x90, 0x90] };
    let text_relocs =
        if import.data { vec![] } else { vec![Reloc { offset: 2, symbol: 1, kind: REL_REL32 }] };
    let mut symbols = vec![
        symbol(".idata$6", 5, false, false),
        symbol(imp, 3, true, false),
        symbol(head, 0, true, false),
    ];
    if !import.data {
        symbols.push(symbol(import.name.clone(), 1, true, true));
    }
    coff(
        &[
            section(".text", text, SEC_TEXT | ALIGN_4, text_relocs),
            section(
                ".idata$7",
                vec![0; 4],
                SEC_DATA | ALIGN_4,
                vec![Reloc { offset: 0, symbol: 2, kind: REL_ADDR32NB }],
            ),
            section(".idata$5", thunk.clone(), SEC_DATA | ALIGN_8, thunk_relocs()),
            section(".idata$4", thunk, SEC_DATA | ALIGN_8, thunk_relocs()),
            section(".idata$6", hint_name, SEC_DATA | ALIGN_2, vec![]),
        ],
        &symbols,
    )
}

/// Schreibt ein GNU-`ar`-Archiv mit Symbolverzeichnis und langer Namenstabelle.
fn archive(members: &[(String, Vec<u8>, Vec<String>)]) -> Vec<u8> {
    let mut names = Vec::new();
    let mut name_refs = Vec::new();
    for (name, _, _) in members {
        name_refs.push(format!("/{}", names.len()));
        names.extend_from_slice(name.as_bytes());
        names.extend_from_slice(b"/\n");
    }
    if names.len() % 2 != 0 {
        names.push(b'\n');
    }

    let symbol_count: usize = members.iter().map(|m| m.2.len()).sum();
    let mut index_len = 4 + 4 * symbol_count;
    index_len += members.iter().flat_map(|m| &m.2).map(|s| s.len() + 1).sum::<usize>();
    let index_padded = index_len + index_len % 2;

    let mut offset = 8 + 60 + index_padded + 60 + names.len();
    let mut offsets = Vec::new();
    for (_, data, _) in members {
        offsets.push(offset as u32);
        offset += 60 + data.len() + data.len() % 2;
    }

    let header = |out: &mut Vec<u8>, name: &str, size: usize| {
        out.extend_from_slice(
            format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n", 0, 0, 0, 644).as_bytes(),
        );
    };

    let mut out = b"!<arch>\n".to_vec();
    header(&mut out, "/", index_padded);
    out.extend_from_slice(&(symbol_count as u32).to_be_bytes());
    for (i, (_, _, symbols)) in members.iter().enumerate() {
        for _ in symbols {
            out.extend_from_slice(&offsets[i].to_be_bytes());
        }
    }
    for symbol in members.iter().flat_map(|m| &m.2) {
        out.extend_from_slice(symbol.as_bytes());
        out.push(0);
    }
    if index_len % 2 != 0 {
        out.push(0);
    }
    header(&mut out, "//", names.len());
    out.extend_from_slice(&names);
    for (i, (_, data, _)) in members.iter().enumerate() {
        header(&mut out, &name_refs[i], data.len());
        out.extend_from_slice(data);
        if data.len() % 2 != 0 {
            out.push(b'\n');
        }
    }
    out
}

fn parse_def(text: &str) -> Vec<Import> {
    let mut imports = Vec::new();
    let mut in_exports = false;
    for line in text.lines() {
        let line = line.split(';').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or("");
        if first.eq_ignore_ascii_case("EXPORTS") {
            in_exports = true;
            continue;
        }
        if first.eq_ignore_ascii_case("LIBRARY") || first.eq_ignore_ascii_case("NAME") {
            in_exports = false;
            continue;
        }
        if !in_exports {
            continue;
        }
        let mut import = Import {
            name: first.trim_matches('"').to_string(),
            ordinal: None,
            by_ordinal: false,
            data: false,
        };
        for word in words {
            if let Some(ordinal) = word.strip_prefix('@') {
                import.ordinal = ordinal.parse().ok();
            } else if word.eq_ignore_ascii_case("NONAME") {
                import.by_ordinal = true;
            } else if word.eq_ignore_ascii_case("DATA") {
                import.data = true;
            }
        }
        imports.push(import);
    }
    imports
}

fn run() -> Result<(), String> {
    let (mut def, mut dll, mut lib, mut prefix) = (None, None, None, None);
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-d" => def = args.next(),
            "-D" => dll = args.next(),
            "-l" => lib = args.next(),
            "--temp-prefix" => prefix = args.next(),
            "-m" => {
                let machine = args.next().unwrap_or_default();
                if machine != "i386:x86-64" {
                    return Err(format!("nicht unterstuetzte Architektur: {machine}"));
                }
            }
            "-f" => {
                args.next();
            }
            _ => {}
        }
    }
    let def = def.ok_or("-d fehlt")?;
    let dll = dll.ok_or("-D fehlt")?;
    let lib = lib.ok_or("-l fehlt")?;
    let prefix = prefix.unwrap_or_else(|| dll.clone());

    // Der volle Ausgabepfad macht die Marken je Crate eindeutig. Sonst wuerden sich
    // Importe derselben DLL aus verschiedenen Crates in die Quere kommen.
    let label: String =
        lib.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    let head = format!("_head_{label}");
    let iname = format!("__{label}_iname");

    let text = fs::read_to_string(&def).map_err(|e| format!("{def}: {e}"))?;
    let imports = parse_def(&text);

    // Der Linker sortiert nach Dateinamen: h (Kopf) < s (Symbole) < t (Ende).
    let mut members = vec![(format!("{prefix}h.o"), head_object(&head, &iname), vec![head.clone()])];
    for (i, import) in imports.iter().enumerate() {
        let mut symbols = vec![format!("__imp_{}", import.name)];
        if !import.data {
            symbols.push(import.name.clone());
        }
        members.push((format!("{prefix}s{i:05}.o"), import_object(import, &head), symbols));
    }
    members.push((format!("{prefix}t.o"), tail_object(&iname, &dll), vec![iname.clone()]));

    fs::write(&lib, archive(&members)).map_err(|e| format!("{lib}: {e}"))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("dlltool-Ersatz: {message}");
            ExitCode::FAILURE
        }
    }
}
