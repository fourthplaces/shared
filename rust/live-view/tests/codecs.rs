use live_view::*;
fn node(id: &str, v: i32, children: Tree<i32>) -> Node<i32> {
    Node {
        id: id.into(),
        value: v,
        children,
    }
}
#[test]
fn list_frame_and_timeline_laws() {
    let c = ordered_list(|x: &u8| *x);
    let rev = vec![vec![1, 2], vec![3, 1, 2], vec![2, 3], vec![2, 3]];
    let bundle = diff_timeline(&rev, &c).unwrap();
    for (i, r) in rev.iter().enumerate() {
        assert_eq!(at_step(&bundle, i, &c).as_ref(), Some(r))
    }
    assert!(at_step(&bundle, 4, &c).is_none());
    let old = Snapshot {
        cursor: Cursor("a".into()),
        value: rev[0].clone(),
        truncated: false,
    };
    let patch = Frame::Patch {
        base: old.cursor.clone(),
        cursor: Cursor("b".into()),
        patch: c.diff(&old.value, &rev[1]).unwrap(),
        truncated: false,
    };
    let apply = |s: &Vec<u8>, p: &Vec<Splice<u8>>| c.apply(s, p);
    assert_eq!(reduce_frame(None, patch.clone(), apply), Applied::Reset);
    let Applied::Ready(next) = reduce_frame(Some(old.clone()), patch.clone(), apply) else {
        panic!()
    };
    assert_eq!(
        reduce_frame(Some(next.clone()), patch, apply),
        Applied::Ready(next)
    );
    for (index, insert) in [(4, vec![]), (0, vec![1])] {
        let frame = Frame::Patch {
            base: old.cursor.clone(),
            cursor: Cursor("c".into()),
            patch: vec![Splice {
                index,
                insert,
                delete_count: 0,
            }],
            truncated: false,
        };
        assert_eq!(
            reduce_frame(Some(old.clone()), frame, apply),
            Applied::Reset
        );
    }
    assert_eq!(
        serde_json::to_string(&Frame::<(), Never>::Revoke).unwrap(),
        r#"{"type":"revoke"}"#
    );
}
#[test]
fn text_and_selective_tree_edits() {
    let c = text_splice();
    let a = "x😀Z".to_string();
    let b = "x😁y".to_string();
    let p = c.diff(&a, &b).unwrap();
    assert_eq!((p.start, p.delete_count), (1, 3));
    assert_eq!(c.apply(&a, &p), Some(b));
    assert!(c
        .apply(
            &a,
            &TextSplice {
                start: 2,
                delete_count: 0,
                insert: "".into()
            }
        )
        .is_none());
    let a = vec![
        node("a", 0, vec![node("b", 1, vec![])]),
        node("c", 2, vec![]),
    ];
    let b = vec![
        node("b", 3, vec![node("d", 4, vec![])]),
        node("a", 0, vec![]),
    ];
    let c = tree_patch();
    let p = c.diff(&a, &b).unwrap();
    assert_eq!(c.apply(&a, &p), Some(b));
    let hunk = p
        .into_iter()
        .filter(|op| matches!(op, TreeOp::Update { .. }))
        .collect();
    assert_eq!(c.apply(&a, &hunk).unwrap()[0].children[0].value, 3);
    assert!(c
        .apply(
            &a,
            &vec![TreeOp::Move {
                id: "a".into(),
                parent: Some("b".into()),
                index: 0
            }]
        )
        .is_none());
}

#[test]
fn removing_an_earlier_sibling_does_not_move_survivors() {
    let a = node("a", 0, vec![]);
    let b = node("b", 0, vec![]);
    let c = tree_patch();
    let before = vec![a, b.clone()];
    let after = vec![b];
    let patch = c.diff(&before, &after).unwrap();
    assert_eq!(patch, vec![TreeOp::Remove { id: "a".into() }]);
    assert_eq!(c.apply(&before, &patch), Some(after));
}
