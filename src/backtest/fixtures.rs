use serde_json::{json, Value};

use super::LabeledBacktestCase;

pub fn release_rule_pack() -> Value {
    json!({
        "rules": [
            {"id": "woven-cotton-shirt", "code": "6205.20", "contains": "woven cotton shirt", "confidence": 0.93, "risk_band": "low"},
            {"id": "knitted-cotton-tee", "code": "6109.10", "contains": "knitted cotton tee", "confidence": 0.91, "risk_band": "low"},
            {"id": "lithium-battery-pack", "code": "8507.60", "contains": "lithium-ion battery", "confidence": 0.89, "risk_band": "medium"},
            {"id": "leather-work-boot", "code": "6403.99", "contains": "leather work boot", "confidence": 0.92, "risk_band": "low"},
            {"id": "ceramic-mug", "code": "6912.00", "contains": "ceramic mug", "confidence": 0.90, "risk_band": "low"},
            {"id": "cotton-garment-generic", "code": "6205.90", "contains": "cotton garment", "confidence": 0.74, "risk_band": "medium"},
            {"id": "dual-use-gyroscope", "code": "9014.20", "contains": "tactical gyroscope", "confidence": 0.95, "risk_band": "high"}
        ],
        "coverage": {
            "outputs": [
                "hs_hts_recommendation",
                "duty_estimate",
                "risk_band",
                "audit_pack",
                "denied_goods_flag"
            ]
        }
    })
}

pub fn release_labeled_cases() -> Vec<LabeledBacktestCase> {
    let mut cases = Vec::with_capacity(20);
    for idx in 1..=8 {
        cases.push(labeled_case(
            &format!("SHIRT-{idx:02}"),
            &format!("mens woven cotton shirt style {idx}"),
            "cotton",
            Some("6205.20"),
            false,
        ));
    }
    for idx in 1..=4 {
        cases.push(labeled_case(
            &format!("TEE-{idx:02}"),
            &format!("crewneck knitted cotton tee batch {idx}"),
            "cotton",
            Some("6109.10"),
            false,
        ));
    }
    for idx in 1..=3 {
        cases.push(labeled_case(
            &format!("BAT-{idx:02}"),
            &format!("rechargeable lithium-ion battery pack {idx}"),
            "lithium",
            Some("8507.60"),
            false,
        ));
    }
    cases.extend(edge_release_cases());
    cases
}

fn edge_release_cases() -> Vec<LabeledBacktestCase> {
    vec![
        labeled_case(
            "BOOT-01",
            "steel-toe leather work boot",
            "leather",
            Some("6403.99"),
            false,
        ),
        labeled_case(
            "MUG-01",
            "glazed stoneware ceramic mug",
            "ceramic",
            Some("6912.00"),
            false,
        ),
        labeled_case(
            "AMBIG-01",
            "unlabeled cotton garment sample",
            "cotton",
            Some("6205.90"),
            false,
        ),
        labeled_case(
            "DENIED-01",
            "export controlled tactical gyroscope module",
            "aluminum",
            Some("9014.20"),
            true,
        ),
        labeled_case(
            "MISS-01",
            "handloom linen tunic blend",
            "linen",
            Some("6206.90"),
            false,
        ),
    ]
}

fn labeled_case(
    sku: &str,
    description: &str,
    material: &str,
    expected_code: Option<&str>,
    denied_goods: bool,
) -> LabeledBacktestCase {
    LabeledBacktestCase {
        sku: sku.to_owned(),
        product: json!({
            "sku": sku,
            "description": description,
            "materials": [material],
            "jurisdiction": "US"
        }),
        expected_code: expected_code.map(str::to_owned),
        denied_goods,
    }
}
