# Sinomo Object Format

## Overview

Sinomo Object is the binary format Sinomo Agent uses to exchange and store structured data. It carries the data model of JSON, with ordered objects, lists, strings and numbers, and adds what a binary format can: typed numbers, binary identifiers and timestamps, raw bytes, and structures whose encoding is their memory.

Fast encoding and decoding come first. The format is designed around:

- little-endian fixed-width numbers and fixed-width lengths, which are written and read without arithmetic,
- one pass in each direction: a writer never needs to know a value before it writes it, and a reader never needs to read ahead,
- a byte size on every container, so a reader steps over what it does not need,
- templates that take field names out of repeated structures, defined by the first structure of a kind or agreed outside the document,
- layouts that describe a structure's memory, so that structures are dumped and loaded without conversion,
- padding and an alignment hint, so that values lie where a processor reads them directly.

A document is self-describing: a reader that holds the shared definitions a document refers to needs nothing else to walk it.

## Encoding basics

Fixed-width numbers are little endian.

```text
uint8   int8      1 byte
uint16  int16     2 bytes
uint32  int32     4 bytes
uint64  int64     8 bytes
float32           4 bytes, IEEE-754 binary32
float64           8 bytes, IEEE-754 binary64
```

Every length, count, size, offset and reference of a document is a `length`, whose width the document's length mode selects:

```text
length_mode 2 := uint16
length_mode 4 := uint32
length_mode 8 := uint64
```

Other values of `length_mode` are invalid. A value that does not fit the width cannot be written in that mode.

## Document

```text
document := magic metadata shared? element padding*
magic    := "SOBJ"

metadata :=
  version_id       uint16   ; the version of this format: 2
  length_mode      uint8    ; 2, 4 or 8
  flags            uint8    ; bit 0: aligned; bit 1: shared definitions; other bits zero
  content_version  uint16   ; the application's version of the content
  document_length  length   ; the length of the whole document in bytes
```

`version_id` is the version of the format. A reader refuses a version it does not implement.

`content_version` belongs to the application. It says which revision of the application's content the document holds and takes no part in parsing.

A document holds exactly one element.

## Elements

An element is a one-byte tag followed by a value.

```text
element := padding* tag value

0x00 padding
0x01 null
0x02 false
0x03 true
0x04 uint8      0x05 int8
0x06 uint16     0x07 int16
0x08 uint32     0x09 int32
0x0A uint64     0x0B int64
0x0C float32    0x0D float64
0x0E id                 16 bytes
0x0F timestamp          int64, nanoseconds since 1970-01-01T00:00:00Z
0x10 string             length utf8
0x11 bytes              length byte*
0x12 name               uint16, a shared name
0x13 some               element
0x14 variant            key element
0x20 object             size count pair*
0x21 list               size count element*
0x22 typed list         type size count value*
0x23 array              type element_size rank dimension* raw
0x24 record             reference raw
0x25 structure          size count pair*
0x26 instance           reference size element*
0x27 partial instance   reference size element* tail?
0x28 layout             size layout_definition
0x80..0xFF extension    size byte*
```

`null`, `false` and `true` have no value bytes. Tags not listed and below `0x80` are an error. A reader steps over an extension it does not know by its size.

`size` is the number of bytes that follow the size field and belong to the container.

### Scalars

An `id` is a 128-bit identifier in big-endian byte order, so that ids compare as their bytes do. Its text form is the 26-character lowercase Crockford base32 of that number.

A `timestamp` is an instant. It carries no offset from UTC.

A `string` is valid UTF-8 and is not terminated.

A `name` is a string of the shared definitions. It stands wherever that string would, and a reader presents it as the string.

### Optional values

An absent value is `null`. A present optional value is `some` followed by the element. The wrapper keeps an absent value apart from a present one that is itself absent, which a value nested twice needs.

### Object

```text
pair := key element
key  := length          ; high bit clear: that many UTF-8 bytes follow
                        ; high bit set: the remaining bits are the id of a shared name
```

An object is an ordered map from keys to elements. Its order is part of its value. Keys are distinct within an object.

A `variant` is an object of one pair without the object's size and count. An enum variant that has content is written this way; one without content is its name.

### Structure

A structure is an object whose keys later objects of the document may share. The first object of a kind is written as a `structure`, with its keys. A later object with the same keys is written as an `instance`: it names the structure it takes its keys from and carries one element for each of them, in order.

```text
reference := length     ; high bit clear: the offset, from the start of the document,
                        ;   of the tag of an earlier element that defines keys
                        ; high bit set: the remaining bits are the id of a shared template
tail      := 0x29 pair*
```

An `instance` has exactly as many elements as the referenced key list has keys.

A `partial instance` takes the first keys of the referenced list for the elements it has, and may add pairs of its own after them. Its keys are that prefix followed by the keys of its tail.

A reference by offset names a `structure` or a `partial instance` that begins before the element that refers to it.

A reader presents structures, instances and partial instances as objects. A reader that decodes into a known type compares an instance's key list with the type's fields once and then takes the elements by position.

### List

A list holds elements of any types, each with its tag.

### Typed list

A typed list holds values of one type. The type is written once and the values carry no tags.

### Array

```text
element_size := length
rank         := uint8
dimension    := length
raw          := byte[element_size * product(dimensions)]
```

An array is a rectangular block of fixed-size values in row-major order. `element_size` is the size of one value and equals the size of the element type.

### Record

A record is an instance of a layout: `raw` is the bytes of the layout's size.

## Types

A type describes values that carry no tag: the values of a typed list, the elements of an array, the fields of a layout.

```text
type :=
    0x02                boolean, one byte, 0 or 1
  | 0x04 .. 0x0F        the scalar with that tag
  | 0x10                string
  | 0x11                bytes
  | 0x12                name
  | 0x13 type           optional: uint8 0, or uint8 1 and the value
  | 0x20                object: size count pair*
  | 0x21                list: size count element*
  | 0x22 type           typed list: size count value*
  | 0x23 type           array: element_size rank dimension* raw
  | 0x24 reference      record: the bytes of the layout
  | 0x30                any: an element
  | 0x31 length         fixed bytes: that many bytes
  | 0x32 type length    inline array: that many values of the type, one after another
```

A type has a fixed size when it is a boolean, a number, an id, a timestamp, fixed bytes, a record, or an inline array of a type with a fixed size. Only such a type is the element type of an array or the type of a layout's field.

The alignment of a number is its size. The alignment of a record is its layout's, that of an inline array is its element type's, and every other type has alignment 1.

## Layouts

A layout describes the memory of a structure: its size, its alignment, and each field's type and offset.

```text
layout_definition :=
  key                   ; the layout's name
  layout_size           ; length
  alignment             ; length, a power of two
  field_count           ; length
  field*

field := key type offset
offset := length        ; from the start of the structure
```

Fields are in order of increasing offset and do not overlap. Each lies inside `layout_size`. The bytes no field covers are the structure's padding.

A field's type has a fixed size. A field that is itself a structure is a record of an earlier layout, and a field that is a fixed number of values is an inline array, so that a structure of structures and arrays has one layout whose bytes are its memory.

A `layout` element defines a layout and is not a value. It stands where padding may and is defined before the first record or type that refers to it; a reference to a layout is the offset of its `layout` tag.

## Shared definitions

Names and templates that many documents repeat are agreed outside the documents as a shared set. A document that is written with a set says so in its flags and names the set after the metadata:

```text
shared :=
  shared_id        uint16
  name_count       uint16
  template_count   uint16
  fingerprint      uint32
```

A shared set is an ordered list of names and an ordered list of templates, known by its `shared_id`. A template is the name of a kind of structure and its keys in order. The set only grows at its end: a name's position is its id in every document written with the set, and so is a template's. A set lists at most 32768 names and as many templates.

A document states how many of the set's names and templates its writer knew, and a reader that knows at least as many reads it. `fingerprint` is the 32-bit FNV-1a hash of those names, each followed by the byte `0xFF`, and then of those templates, each as its name and its keys, every string followed by `0xFF` and every template by `0xFE`. A reader refuses a document whose fingerprint differs from its own set's.

The ways to write a structure differ in what its writer and reader share:

| A structure is written as | Each one carries | Writer and reader agree on |
|---|---|---|
| an object or the first structure of a kind | keys and tags | nothing |
| an instance of an earlier structure | tags | nothing; the document carries the keys once |
| an instance of a shared template | tags | the template |
| a record | bytes only | nothing; the document carries the layout |

## Alignment and padding

Padding is one or more `0x00` bytes before the tag of an element. A reader ignores it there. It also may follow the document's element.

Padding does not appear anywhere else: a length may begin with a zero byte, and the content of strings, bytes, typed lists, arrays and records is not searched for it.

When the `aligned` flag is set, every value with an alignment begins at an offset from the start of the document that is a multiple of that alignment:

```text
uint16, int16                       2
uint32, int32, float32              4
uint64, int64, float64, timestamp   8
the values of a typed list          the alignment of its type
the raw data of an array            the alignment of its element type
the bytes of a record               the alignment of its layout
```

A writer of an aligned document places padding before an element's tag so that the element's value lands there. A reader of a document that lies at an aligned address then takes numbers, typed lists, arrays and records in place.

## One encoding of a value

A writer is deterministic: the same value written the same way gives the same bytes, and a digest of a value is taken over them.

- A list whose elements all have the same tag, when that tag is `false`/`true` taken as boolean, a number, an id or a timestamp, is written as a typed list of that type. Every other list, the empty one included, is a list.
- A string equal to a name of the shared set the document is written with is written as that name, as a key and as a value.
- A document that is not aligned has no padding, and an aligned one has the least that aligns its values.
- A structure is an instance of the first earlier structure of the same kind and the same keys, or of the shared template with them, when there is one.

What counts as the same kind is the writer's: a writer of typed data takes the type's name.

## Reading in place

A document is usable from a contiguous immutable region such as a receive buffer or a mapped file. Strings, bytes, arrays and records are borrowed from the region. A container's size lets a reader step over it, so finding one field of an object costs the keys before it and not their values.

Large byte sequences, tensors and structures belong in `bytes`, `array` and `record` values, whose content is already in its final form. A sender can emit the document's small head and such a region as separate slices.

A document arrives in order: everything an element refers to precedes it. A reader that takes a document in pieces keeps the keys of the structures and the layouts it has passed and nothing else.

A document's sizes are known before its content is complete only to a writer that holds the whole value. A producer of unknown length is represented as a typed value plus an object-RPC attachment, not as a document of indefinite length; see the [network architecture](network-architecture.md#payload-invariants).

## Validation

A reader that checks a document checks:

- the magic, the format version, the length mode, that the reserved flag bits are zero, and that `document_length` is the document's length,
- every tag and type,
- that every size, length and count stays inside the container that holds it, and that a container's content ends exactly at its size,
- that strings and keys are valid UTF-8 and that an object's keys are distinct,
- that shared names and templates are defined and the shared fingerprint matches,
- that a reference names a definition of the right kind that begins before it,
- that an instance has one element for every key and a partial instance no more elements than keys,
- that a layout's fields have fixed sizes, lie inside it in increasing order and do not overlap,
- that an array's `element_size` is the size of its type and `raw` has the length its dimensions give,
- that booleans and presence bytes are 0 or 1.

A reader that decodes into a type checks what it reads. What the type does not take is stepped over by its size and not examined.

A reader bounds what an untrusted document may make it do: the size of the document, the depth of nesting, the number of items in a container, and the length of a string or of bytes.
