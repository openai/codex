For object-shaped UI tree types, pair `#[serde(remote = "Self")]` with
`impl_object_serde!` in `decode.rs`. Always decode through the `Deserialize` trait.
Only the guard may call the inherent `Type::deserialize`, which accepts positional arrays.
