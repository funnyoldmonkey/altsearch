//! Pure-Rust Windows resource compiler (`RT_ICON`, `RT_GROUP_ICON`, `RT_MANIFEST`).
//! Generates a standard AMD64 COFF `.rsrc` object file with zero external tools
//! (`rc.exe` / `windres.exe` are not required).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_MANIFEST: u32 = 24;
const LANG_EN_US: u32 = 0x0409;

const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_SCN_CNT_INITIALIZED_DATA: u32 = 0x0000_0040;
const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
const IMAGE_REL_AMD64_ADDR32NB: u16 = 0x0003;
const IMAGE_SYM_CLASS_STATIC: u8 = 3;

const MANIFEST_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="amd64" name="AltSearch.App" type="win32"/>
  <description>AltSearch - Instant System-Wide Search</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
    </application>
  </compatibility>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>
"#;

struct ResourceItem {
    type_id: u32,
    name_id: u32,
    lang_id: u32,
    data: Vec<u8>,
}

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn align4(buf: &mut Vec<u8>) {
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}

fn parse_ico(ico_bytes: &[u8]) -> Result<(Vec<ResourceItem>, Vec<u8>), String> {
    if ico_bytes.len() < 6 {
        return Err("ICO file too short".into());
    }
    let reserved = u16::from_le_bytes([ico_bytes[0], ico_bytes[1]]);
    let ico_type = u16::from_le_bytes([ico_bytes[2], ico_bytes[3]]);
    let count = u16::from_le_bytes([ico_bytes[4], ico_bytes[5]]);
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err("Invalid ICO header".into());
    }
    let dir_end = 6 + (count as usize) * 16;
    if ico_bytes.len() < dir_end {
        return Err("ICO directory truncated".into());
    }

    let mut icons = Vec::with_capacity(count as usize);
    let mut grp = Vec::with_capacity(6 + (count as usize) * 14);
    push_u16(&mut grp, 0); // idReserved
    push_u16(&mut grp, 1); // idType = 1 (icon)
    push_u16(&mut grp, count); // idCount

    for i in 0..(count as usize) {
        let e = &ico_bytes[6 + i * 16..6 + (i + 1) * 16];
        let width = e[0];
        let height = e[1];
        let color_count = e[2];
        let entry_res = e[3];
        let planes = u16::from_le_bytes([e[4], e[5]]);
        let bit_count = u16::from_le_bytes([e[6], e[7]]);
        let bytes_in_res = u32::from_le_bytes([e[8], e[9], e[10], e[11]]);
        let image_offset = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;

        let end = image_offset.saturating_add(bytes_in_res as usize);
        if end > ico_bytes.len() {
            return Err(format!("ICO image {} out of bounds", i));
        }

        let icon_id = (i + 1) as u32;
        icons.push(ResourceItem {
            type_id: RT_ICON,
            name_id: icon_id,
            lang_id: LANG_EN_US,
            data: ico_bytes[image_offset..end].to_vec(),
        });

        // GRPICONDIRENTRY (14 bytes)
        grp.push(width);
        grp.push(height);
        grp.push(color_count);
        grp.push(entry_res);
        push_u16(&mut grp, planes);
        push_u16(&mut grp, bit_count);
        push_u32(&mut grp, bytes_in_res);
        push_u16(&mut grp, icon_id as u16);
    }

    Ok((icons, grp))
}

fn write_dir_header(buf: &mut Vec<u8>, id_entries: u16) {
    push_u32(buf, 0); // Characteristics
    push_u32(buf, 0); // TimeDateStamp
    push_u16(buf, 0); // MajorVersion
    push_u16(buf, 0); // MinorVersion
    push_u16(buf, 0); // NumberOfNamedEntries
    push_u16(buf, id_entries);
}

fn build_rsrc_coff(mut items: Vec<ResourceItem>) -> Vec<u8> {
    // Sort by (type_id, name_id, lang_id) as required by Windows PE loader.
    items.sort_by_key(|x| (x.type_id, x.name_id, x.lang_id));

    // Group into Type -> Name -> Item indices
    let mut types: Vec<(u32, Vec<(u32, Vec<usize>)>)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if let Some((_, names)) = types.last_mut().filter(|(t, _)| *t == item.type_id) {
            if let Some((_, langs)) = names.last_mut().filter(|(n, _)| *n == item.name_id) {
                langs.push(idx);
            } else {
                names.push((item.name_id, vec![idx]));
            }
        } else {
            types.push((item.type_id, vec![(item.name_id, vec![idx])]));
        }
    }

    // Calculate exact offsets inside `.rsrc` section:
    // [Level 1 dir] [Level 2 dirs] [Level 3 dirs] [Data entries] [Data payloads]
    let l1_size = 16 + types.len() * 8;
    let mut l2_offsets = Vec::with_capacity(types.len());
    let mut cursor = l1_size;
    for (_, names) in &types {
        l2_offsets.push(cursor);
        cursor += 16 + names.len() * 8;
    }

    let mut l3_offsets = Vec::new();
    for (_, names) in &types {
        let mut name_l3 = Vec::with_capacity(names.len());
        for (_, langs) in names {
            name_l3.push(cursor);
            cursor += 16 + langs.len() * 8;
        }
        l3_offsets.push(name_l3);
    }

    let data_entries_start = cursor;
    let mut data_entry_offsets = vec![0usize; items.len()];
    for (idx, _) in items.iter().enumerate() {
        data_entry_offsets[idx] = cursor;
        cursor += 16;
    }

    // Build `.rsrc` raw bytes
    let mut rsrc = Vec::with_capacity(cursor + 65536);

    // Level 1 directory
    write_dir_header(&mut rsrc, types.len() as u16);
    for (ti, (type_id, _)) in types.iter().enumerate() {
        push_u32(&mut rsrc, *type_id);
        push_u32(&mut rsrc, 0x8000_0000 | (l2_offsets[ti] as u32));
    }

    // Level 2 directories
    for (ti, (_, names)) in types.iter().enumerate() {
        debug_assert_eq!(rsrc.len(), l2_offsets[ti]);
        write_dir_header(&mut rsrc, names.len() as u16);
        for (ni, (name_id, _)) in names.iter().enumerate() {
            push_u32(&mut rsrc, *name_id);
            push_u32(&mut rsrc, 0x8000_0000 | (l3_offsets[ti][ni] as u32));
        }
    }

    // Level 3 directories
    for (ti, (_, names)) in types.iter().enumerate() {
        for (ni, (_, langs)) in names.iter().enumerate() {
            debug_assert_eq!(rsrc.len(), l3_offsets[ti][ni]);
            write_dir_header(&mut rsrc, langs.len() as u16);
            for &item_idx in langs {
                push_u32(&mut rsrc, items[item_idx].lang_id);
                push_u32(&mut rsrc, data_entry_offsets[item_idx] as u32);
            }
        }
    }

    debug_assert_eq!(rsrc.len(), data_entries_start);
    // Reserve space for IMAGE_RESOURCE_DATA_ENTRY structs
    for item in &items {
        push_u32(&mut rsrc, 0); // OffsetToData (patched by ADDR32NB relocation)
        push_u32(&mut rsrc, item.data.len() as u32);
        push_u32(&mut rsrc, 0); // CodePage
        push_u32(&mut rsrc, 0); // Reserved
    }

    // Append resource payloads (4-byte aligned) and track offsets
    let mut payload_offsets = vec![0u32; items.len()];
    for (idx, item) in items.iter().enumerate() {
        align4(&mut rsrc);
        payload_offsets[idx] = rsrc.len() as u32;
        rsrc.extend_from_slice(&item.data);
    }
    align4(&mut rsrc);

    // Assemble COFF object:
    // 20-byte COFF header + 40-byte section header + rsrc + relocs + symbols + 4-byte strtab
    let section_raw_offset: u32 = 20 + 40;
    let reloc_offset: u32 = section_raw_offset + rsrc.len() as u32;
    let num_items = items.len();
    let symtab_offset: u32 = reloc_offset + (num_items as u32) * 10;

    let mut obj = Vec::with_capacity(symtab_offset as usize + num_items * 18 + 4);

    // COFF Header (20 bytes)
    push_u16(&mut obj, IMAGE_FILE_MACHINE_AMD64);
    push_u16(&mut obj, 1); // NumberOfSections
    push_u32(&mut obj, 0); // TimeDateStamp
    push_u32(&mut obj, symtab_offset);
    push_u32(&mut obj, num_items as u32);
    push_u16(&mut obj, 0); // SizeOfOptionalHeader
    push_u16(&mut obj, 0); // Characteristics

    // Section Header ".rsrc" (40 bytes)
    obj.extend_from_slice(b".rsrc\0\0\0");
    push_u32(&mut obj, 0); // VirtualSize
    push_u32(&mut obj, 0); // VirtualAddress
    push_u32(&mut obj, rsrc.len() as u32); // SizeOfRawData
    push_u32(&mut obj, section_raw_offset);
    push_u32(&mut obj, reloc_offset);
    push_u32(&mut obj, 0); // PointerToLinenumbers
    push_u16(&mut obj, num_items as u16); // NumberOfRelocations
    push_u16(&mut obj, 0); // NumberOfLinenumbers
    push_u32(
        &mut obj,
        IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ,
    );

    // Section raw data
    obj.extend_from_slice(&rsrc);

    // Relocations (10 bytes each)
    for idx in 0..num_items {
        push_u32(&mut obj, data_entry_offsets[idx] as u32);
        push_u32(&mut obj, idx as u32); // SymbolTableIndex
        push_u16(&mut obj, IMAGE_REL_AMD64_ADDR32NB);
    }

    // Symbol Table (18 bytes each)
    for (idx, &payload_off) in payload_offsets.iter().enumerate() {
        let name = format!("r{:07}", idx);
        debug_assert_eq!(name.len(), 8);
        obj.extend_from_slice(name.as_bytes());
        push_u32(&mut obj, payload_off);
        push_u16(&mut obj, 1); // SectionNumber (1-based)
        push_u16(&mut obj, 0); // Type
        obj.push(IMAGE_SYM_CLASS_STATIC);
        obj.push(0); // NumberOfAuxSymbols
    }

    // Empty COFF String Table (4-byte length = 4)
    push_u32(&mut obj, 4);

    obj
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/altsearch.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("assets").join("altsearch.ico");
    let ico_bytes = fs::read(&ico_path).expect("failed to read assets/altsearch.ico");

    let (mut items, grp_icon) = parse_ico(&ico_bytes).expect("failed to parse altsearch.ico");
    items.push(ResourceItem {
        type_id: RT_GROUP_ICON,
        name_id: 1,
        lang_id: LANG_EN_US,
        data: grp_icon,
    });
    items.push(ResourceItem {
        type_id: RT_MANIFEST,
        name_id: 1,
        lang_id: LANG_EN_US,
        data: MANIFEST_XML.as_bytes().to_vec(),
    });

    let coff_bytes = build_rsrc_coff(items);
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj_path = Path::new(&out_dir).join("altsearch_res.o");
    fs::write(&obj_path, coff_bytes).expect("failed to write altsearch_res.o");

    println!("cargo:rustc-link-arg-bins={}", obj_path.display());
}
