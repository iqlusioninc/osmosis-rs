use super::*;

// First v33 group, gauge 35658, before and after the standalone hook.
// The same hook in a full epoch observes the earlier fee swaps as well.
const BEFORE: &str = "08ca960212500a0b3131303430333939323530122008b88102120a323639303734303835391a0e3136373432343536343833323930121f088717120a383334393635383339311a0e3135333631363432363939343337";
const AFTER: &str = "08ca9602124f0a0a38323331383931323931122008b88102120a323733353633393635371a0e3136373435313932313232393437121f088717120a353439363235313633341a0e3135333637313338393531303731";

#[test]
fn group_weight_wire_matches_v33() -> Result<()> {
    let mut group: Group = decode(&hex::decode(BEFORE)?)?;
    let updated = group.sync(|id| {
        Ok(Int::from_u64(match id {
            32952 => 16_745_192_122_947,
            2951 => 15_367_138_951_071,
            _ => anyhow::bail!("unexpected gauge"),
        }))
    })?;
    assert_eq!(updated, Outcome::Write);
    assert_eq!(hex::encode(group.encode_to_vec()), AFTER);
    Ok(())
}

#[test]
fn one_unchanged_pool_keeps_all_old_weights() -> Result<()> {
    let mut group: Group = decode(&hex::decode(BEFORE)?)?;
    let result = group.sync(|id| {
        Ok(Int::from_u64(if id == 32952 {
            16_745_192_122_947
        } else {
            15_361_642_699_437
        }))
    })?;
    assert_eq!(result, Outcome::Keep);
    assert_eq!(hex::encode(group.encode_to_vec()), BEFORE);
    assert_eq!(group.sync(|_| Ok(Int::zero()))?, Outcome::Skip);
    assert!(group.sync(|_| anyhow::bail!("missing proof")).is_err());
    Ok(())
}
