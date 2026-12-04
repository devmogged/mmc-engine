use proc_macro2::TokenStream;
use quote::quote;
use serde::Deserialize;

#[derive(Deserialize)]
struct SupportData {
    shapes: Vec<Vec<[f64; 6]>>,
    records: Vec<(u16, u8, bool)>,
    states: Vec<u16>,
}

pub fn build() -> TokenStream {
    let data: SupportData = serde_json::from_slice(
        &std::fs::read(crate::asset_path("block_support_shapes.json"))
            .expect("read extracted block support data"),
    )
    .expect("parse extracted block support data");
    assert!(
        data.records
            .iter()
            .all(|&(shape, center, _)| { usize::from(shape) < data.shapes.len() && center < 64 })
    );
    assert!(
        data.states
            .iter()
            .all(|&id| usize::from(id) < data.records.len())
    );
    let shapes = data.shapes.iter().map(|shape| {
        let boxes = shape.iter().map(|&[x0, y0, z0, x1, y1, z1]| {
            quote! { [#x0, #y0, #z0, #x1, #y1, #z1] }
        });
        quote! { &[#(#boxes),*] }
    });
    let records = data.records.iter().map(|&(shape, center, offset)| {
        quote! { (#shape, #center, #offset) }
    });
    let states = data.states;
    quote! {
        pub(super) const SHAPES: &[&[[f64; 6]]] = &[#(#shapes),*];
        pub(super) const RECORDS: &[(u16, u8, bool)] = &[#(#records),*];
        pub(super) const STATES: &[u16] = &[#(#states),*];
    }
}
