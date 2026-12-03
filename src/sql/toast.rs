//! The row-size check: whether a new row fits a heap tuple of PostgreSQL 18.6.
//! A tuple longer than `TOAST_TUPLE_THRESHOLD` (2032 bytes) has its widest
//! values compressed with pglz and, while it is still longer than
//! `TOAST_TUPLE_TARGET`, moved to the table's TOAST relation, as
//! `toast_tuple_find_biggest_attribute` picks them; a tuple still longer than
//! `MaxHeapTupleSize` is refused with `row is too big`. The values are sized
//! from their own bytes: pos3ql does not store a value in a TOAST form.
//! <https://github.com/postgres/postgres/blob/REL_18_6/src/backend/access/heap/heaptoast.c>
//! <https://github.com/postgres/postgres/blob/REL_18_6/src/backend/access/table/toast_helper.c>

use crate::sql::type_layouts::PhysicalLayout;

/// `SizeofHeapTupleHeader`.
const HEAP_TUPLE_HEADER: usize = 23;
/// `TOAST_TUPLE_THRESHOLD` and `TOAST_TUPLE_TARGET` with 8 kB blocks.
const TOAST_TUPLE_TARGET: usize = 2032;
/// `TOAST_TUPLE_TARGET_MAIN`.
const TOAST_TUPLE_TARGET_MAIN: usize = 8160;
/// `MaxHeapTupleSize` with 8 kB blocks.
pub(crate) const MAX_HEAP_TUPLE_SIZE: usize = 8160;
/// `TOAST_POINTER_SIZE`: a one-byte header and `varatt_external`.
pub(crate) const TOAST_POINTER_SIZE: usize = 18;
/// `VARHDRSZ_COMPRESSED`.
const COMPRESSED_HEADER: usize = 8;
/// `VARATT_SHORT_MAX`.
const SHORT_VARLENA_MAX: usize = 127;

/// How a heap tuple holds one value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToastedForm {
    /// As `heap_form_tuple` formed it.
    Inline,
    /// pglz-compressed in line: the datum's `VARSIZE`.
    Compressed(usize),
    /// Saved in the TOAST relation (`toast_save_datum`): the bytes saved,
    /// which `pg_column_size` reports, and whether they are compressed.
    External { saved: usize, compressed: bool },
}

/// One column of the row stored.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ToastColumn<'v> {
    /// The column's type layout, with its `attstorage`.
    pub(crate) layout: PhysicalLayout,
    /// The column compresses with pglz (`attcompression` empty or `p`, under
    /// `default_toast_compression = pglz`).
    pub(crate) pglz: bool,
    /// `None` for NULL; else the varlena's data length after its header
    /// and, when known, the data bytes pglz reads.
    pub(crate) value: Option<(usize, Option<&'v [u8]>)>,
}

/// The row's forms depend on bytes or a compression method the model does
/// not have: a value that must be compressed has no known data bytes, or
/// its column compresses with lz4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Unmodelled;

const fn align_to(offset: usize, alignment: u8) -> usize {
    let by = match alignment {
        b'd' => 8,
        b'i' => 4,
        b's' => 2,
        _ => 1,
    };
    offset.div_ceil(by) * by
}

/// `toast_tuple_init`'s state of one attribute.
#[derive(Clone, Copy)]
struct Attribute {
    /// `tai_size`: the datum's `VARSIZE_ANY`.
    size: usize,
    ignore: bool,
    incompressible: bool,
}

/// The data length of a varlena of `payload` bytes as `heap_form_tuple`
/// stores it uncompressed (`VARSIZE_ANY`).
const fn formed_size(layout: PhysicalLayout, payload: usize) -> usize {
    if layout.storage != b'p' && payload < SHORT_VARLENA_MAX {
        payload + 1
    } else {
        payload + 4
    }
}

/// `heap_compute_data_size` of the row with its values in `forms`.
fn data_size(columns: &[ToastColumn<'_>], forms: &[ToastedForm]) -> usize {
    let mut size = 0usize;
    for (column, form) in columns.iter().zip(forms) {
        let Some((payload, _)) = column.value else {
            continue;
        };
        let layout = column.layout;
        if layout.length > 0 {
            size = align_to(size, layout.alignment) + layout.length as usize;
            continue;
        }
        size = match *form {
            ToastedForm::Inline if formed_size(layout, payload) == payload + 1 => {
                size + payload + 1
            }
            ToastedForm::Inline => align_to(size, layout.alignment) + payload + 4,
            ToastedForm::Compressed(bytes) => align_to(size, layout.alignment) + bytes,
            // A TOAST pointer has a one-byte header and no alignment.
            ToastedForm::External { .. } => size + TOAST_POINTER_SIZE,
        };
    }
    size
}

/// `heap_toast_insert_or_update` of a new row of `columns` into a table
/// with (`has_toast`) or without a TOAST relation: writes each value's form
/// to `forms` and returns the stored tuple's `MAXALIGN`ed length, which
/// `RelationGetBufferForTuple` checks against [`MAX_HEAP_TUPLE_SIZE`].
pub(crate) fn toast_row(
    columns: &[ToastColumn<'_>],
    has_toast: bool,
    forms: &mut [ToastedForm],
) -> Result<usize, Unmodelled> {
    let forms = &mut forms[..columns.len()];
    forms.fill(ToastedForm::Inline);
    let has_nulls = columns.iter().any(|column| column.value.is_none());
    let bitmap = if has_nulls {
        columns.len().div_ceil(8)
    } else {
        0
    };
    let header = (HEAP_TUPLE_HEADER + bitmap).div_ceil(8) * 8;
    let length = |forms: &[ToastedForm]| (header + data_size(columns, forms)).div_ceil(8) * 8;
    // `heap_insert` toasts only a tuple past the threshold.
    if header + data_size(columns, forms) <= TOAST_TUPLE_TARGET {
        return Ok(length(forms));
    }
    let mut attributes = [Attribute {
        size: 0,
        ignore: true,
        incompressible: false,
    }; crate::storage::MAX_RELATION_COLUMNS];
    let attributes = &mut attributes[..columns.len()];
    for ((attribute, column), form) in attributes.iter_mut().zip(columns).zip(forms.iter()) {
        if let Some((payload, _)) = column.value
            && column.layout.length == -1
        {
            match *form {
                ToastedForm::Inline => {
                    attribute.size = formed_size(column.layout, payload);
                    attribute.ignore = column.layout.storage == b'p';
                }
                ToastedForm::Compressed(bytes) => {
                    attribute.size = bytes;
                    attribute.incompressible = true;
                    attribute.ignore = false;
                }
                ToastedForm::External { .. } => {}
            }
        }
    }
    let mut state = Toaster {
        columns,
        has_toast,
        forms,
        attributes,
    };
    let target = TOAST_TUPLE_TARGET - header;
    while state.size() > target {
        let Some(biggest) = state.biggest(true, false) else {
            break;
        };
        if columns[biggest].layout.storage == b'x' {
            state.try_compression(biggest)?;
        } else {
            state.attributes[biggest].incompressible = true;
        }
        if state.attributes[biggest].size > target && has_toast {
            state.externalize(biggest);
        }
    }
    while state.size() > target && has_toast {
        let Some(biggest) = state.biggest(false, false) else {
            break;
        };
        state.externalize(biggest);
    }
    while state.size() > target {
        let Some(biggest) = state.biggest(true, true) else {
            break;
        };
        state.try_compression(biggest)?;
    }
    let target = TOAST_TUPLE_TARGET_MAIN - header;
    while state.size() > target && has_toast {
        let Some(biggest) = state.biggest(false, true) else {
            break;
        };
        state.externalize(biggest);
    }
    Ok(length(state.forms))
}

/// How `toast_compress_datum` treats a value of `payload` data bytes.
pub(crate) enum Compression {
    /// Compressed: the datum's `VARSIZE`.
    Compressed(usize),
    /// pglz keeps no result short enough.
    Incompressible,
    /// The bytes pglz reads of the value are not modelled.
    Unknown,
}

/// [`Compression`] of `value` under pglz, the default
/// `default_toast_compression`.
pub(crate) fn pglz_compression(
    value: &crate::sql::types::Datum<'_>,
    payload: usize,
    arena: &crate::mem::arena::Arena,
) -> Result<Compression, crate::sql::eval::SqlError> {
    let Some(bytes) = pglz_input(value, arena)? else {
        return Ok(Compression::Unknown);
    };
    Ok(match crate::sql::pglz::compressed_size(bytes) {
        Some(length) if length + COMPRESSED_HEADER < payload.saturating_sub(2) => {
            Compression::Compressed(length + COMPRESSED_HEADER)
        }
        _ => Compression::Incompressible,
    })
}

/// The bytes pglz reads of `value` as PostgreSQL stores it: the data of the
/// types pos3ql holds byte for byte, or formed into `scratch` for a tsvector,
/// path or polygon. `None` for a type whose stored data is not modelled.
fn pglz_input<'v>(
    value: &crate::sql::types::Datum<'v>,
    scratch: &'v crate::mem::arena::Arena,
) -> Result<Option<&'v [u8]>, crate::sql::eval::SqlError> {
    use crate::sql::types::Datum;
    Ok(match *value {
        Datum::Text(text) | Datum::Bpchar(text) | Datum::Xml(text) => Some(text.as_bytes()),
        Datum::Json { text, jsonb: false } => Some(text.as_bytes()),
        Datum::Bytea(bytes) => Some(bytes),
        Datum::TsVector(vector) => Some(crate::sql::full_text::vector_stored_data(
            vector.as_str(),
            scratch,
        )?),
        Datum::Geometry { kind, text } => crate::sql::geometry::stored_data(kind, text, scratch)?,
        _ => None,
    })
}

/// Refuses the new row `values` of the table in slot `table` when its
/// stored tuple would pass `MaxHeapTupleSize` (`row is too big`).
pub(crate) fn check_row_size(
    storage: &crate::storage::Storage,
    table: usize,
    txid: u32,
    values: &[crate::sql::types::Datum<'_>],
    arena: &crate::mem::arena::Arena,
) -> Result<(), crate::sql::eval::SqlError> {
    let definition = storage.table_def(table, txid);
    check_row_size_as(
        definition.columns(),
        definition.has_toast,
        &crate::sql::query::postgres_memory::Sizing {
            catalog: Some(&crate::sql::query::storage_catalog(storage, arena, txid)),
            scratch: arena,
        },
        values,
    )
}

/// [`check_row_size`] of a row of a table with the columns `metas`, which
/// has a TOAST relation when `has_toast`: a table a rewrite is still
/// forming. A row whose layout or compression the model does not cover
/// passes: its size is never guessed.
pub(crate) fn check_row_size_as(
    metas: &[crate::storage::ColumnMeta],
    has_toast: bool,
    sizing: &crate::sql::query::postgres_memory::Sizing<'_>,
    values: &[crate::sql::types::Datum<'_>],
) -> Result<(), crate::sql::eval::SqlError> {
    use crate::sql::ast::ColumnCompression;
    // A row that cannot reach the threshold even with four-byte headers and
    // full alignment stays in line.
    let mut bound = (HEAP_TUPLE_HEADER + values.len().div_ceil(8)).div_ceil(8) * 8;
    let mut sized = true;
    for value in values.iter().filter(|value| !value.is_null()) {
        match crate::sql::query::postgres_memory::postgres_stored(Some(sizing), None, value) {
            Some(stored) if stored.layout.length > 0 => {
                bound += stored.layout.length as usize + 7;
            }
            Some(stored) => bound += stored.payload + 4 + 7,
            None => {
                sized = false;
                break;
            }
        }
    }
    if sized && bound <= TOAST_TUPLE_TARGET {
        return Ok(());
    }
    let mut columns = [ToastColumn {
        layout: PhysicalLayout {
            length: 4,
            by_value: true,
            alignment: b'i',
            storage: b'p',
        },
        pglz: true,
        value: None,
    }; crate::storage::MAX_RELATION_COLUMNS];
    if values.len() != metas.len() || values.len() > columns.len() {
        return Ok(());
    }
    for (at, value) in values.iter().enumerate() {
        if value.is_null() {
            continue;
        }
        let Some(stored) =
            crate::sql::query::postgres_memory::postgres_stored(Some(sizing), None, value)
        else {
            return Ok(());
        };
        let mut layout = stored.layout;
        if layout.length == -1 {
            layout.storage = metas[at].storage.code();
        }
        columns[at] = ToastColumn {
            layout,
            pglz: metas[at].compression != ColumnCompression::Lz4,
            value: Some((stored.payload, pglz_input(value, sizing.scratch)?)),
        };
    }
    let mut toasted = [ToastedForm::Inline; crate::storage::MAX_RELATION_COLUMNS];
    match toast_row(
        &columns[..values.len()],
        has_toast,
        &mut toasted[..values.len()],
    ) {
        Ok(length) if length > MAX_HEAP_TUPLE_SIZE => Err(crate::sql_err!(
            crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "row is too big: size {}, maximum size {}",
            length,
            MAX_HEAP_TUPLE_SIZE
        )),
        Ok(_) | Err(Unmodelled) => Ok(()),
    }
}

/// `ToastTupleContext` of one row.
struct Toaster<'r, 'v> {
    columns: &'r [ToastColumn<'v>],
    has_toast: bool,
    forms: &'r mut [ToastedForm],
    attributes: &'r mut [Attribute],
}

impl Toaster<'_, '_> {
    fn size(&self) -> usize {
        data_size(self.columns, self.forms)
    }

    /// `toast_tuple_find_biggest_attribute`: the widest value wider than a
    /// TOAST pointer still to compress, or to move out of line, among the
    /// `main` columns when `main`, else the `extended` and `external` ones.
    fn biggest(&self, for_compression: bool, main: bool) -> Option<usize> {
        let mut biggest = None;
        let mut biggest_size = TOAST_POINTER_SIZE.div_ceil(8) * 8;
        for (at, (attribute, column)) in self.attributes.iter().zip(self.columns).enumerate() {
            if attribute.ignore
                || (for_compression && attribute.incompressible)
                || matches!(self.forms[at], ToastedForm::External { .. })
                || (for_compression && matches!(self.forms[at], ToastedForm::Compressed(_)))
            {
                continue;
            }
            let storage = column.layout.storage;
            if (main && storage != b'm') || (!main && storage != b'x' && storage != b'e') {
                continue;
            }
            if attribute.size > biggest_size {
                biggest = Some(at);
                biggest_size = attribute.size;
            }
        }
        biggest
    }

    /// `toast_tuple_try_compression`: pglz must save more than two bytes
    /// (`toast_compress_datum`).
    fn try_compression(&mut self, at: usize) -> Result<(), Unmodelled> {
        let column = self.columns[at];
        let (payload, bytes) = column.value.ok_or(Unmodelled)?;
        if !column.pglz {
            return Err(Unmodelled);
        }
        let bytes = bytes.ok_or(Unmodelled)?;
        match crate::sql::pglz::compressed_size(bytes) {
            Some(length) if length + COMPRESSED_HEADER < payload.saturating_sub(2) => {
                self.forms[at] = ToastedForm::Compressed(length + COMPRESSED_HEADER);
                self.attributes[at].size = length + COMPRESSED_HEADER;
            }
            _ => self.attributes[at].incompressible = true,
        }
        Ok(())
    }

    /// `toast_tuple_externalize`: the value, compressed or not, is saved in
    /// the TOAST relation and the tuple keeps a pointer.
    fn externalize(&mut self, at: usize) {
        let payload = self.columns[at].value.map_or(0, |(payload, _)| payload);
        self.forms[at] = match self.forms[at] {
            ToastedForm::Compressed(bytes) => ToastedForm::External {
                saved: bytes - 4,
                compressed: true,
            },
            _ => ToastedForm::External {
                saved: payload,
                compressed: false,
            },
        };
        self.attributes[at].ignore = true;
        debug_assert!(self.has_toast);
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    const TEXT: PhysicalLayout = PhysicalLayout {
        length: -1,
        by_value: false,
        alignment: b'i',
        storage: b'x',
    };
    const INT: PhysicalLayout = PhysicalLayout {
        length: 4,
        by_value: true,
        alignment: b'i',
        storage: b'p',
    };

    fn text(bytes: &[u8]) -> ToastColumn<'_> {
        ToastColumn {
            layout: TEXT,
            pglz: true,
            value: Some((bytes.len(), Some(bytes))),
        }
    }

    #[test]
    fn rows_past_the_threshold_compress_their_widest_values() {
        // `pg_column_size` on PostgreSQL 18.6: a 3000-byte run compresses
        // to 44 bytes; two 1500-byte values of one row compress (the row
        // passes 2032 bytes), one alone stays in line.
        let run = [b'x'; 3000];
        let id = ToastColumn {
            layout: INT,
            pglz: true,
            value: Some((0, None)),
        };
        let mut forms = [ToastedForm::Inline; 2];
        toast_row(&[id, text(&run)], true, &mut forms).unwrap();
        assert_eq!(forms[1], ToastedForm::Compressed(44));
        let half = [b'y'; 1500];
        let mut forms = [ToastedForm::Inline; 2];
        toast_row(&[text(&half), text(&half)], true, &mut forms).unwrap();
        assert_eq!(forms, [ToastedForm::Compressed(28), ToastedForm::Inline]);
        let mut forms = [ToastedForm::Inline; 1];
        toast_row(&[text(&half)], true, &mut forms).unwrap();
        assert_eq!(forms, [ToastedForm::Inline]);
        // Incompressible data past the target moves out of line.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let noise: [u8; 4000] = core::array::from_fn(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 24) as u8
        });
        let mut forms = [ToastedForm::Inline; 1];
        toast_row(&[text(&noise)], true, &mut forms).unwrap();
        assert_eq!(
            forms,
            [ToastedForm::External {
                saved: 4000,
                compressed: false
            }]
        );
        // Without the data bytes a value that must be compressed is not
        // modelled.
        let unknown = ToastColumn {
            layout: TEXT,
            pglz: true,
            value: Some((3000, None)),
        };
        assert_eq!(toast_row(&[unknown], true, &mut forms), Err(Unmodelled));
    }
}
