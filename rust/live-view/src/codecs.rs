use crate::Codec;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Splice<T> {
    pub index: usize,
    pub delete_count: usize,
    pub insert: Vec<T>,
}

pub struct OrderedList<F>(F);
pub fn ordered_list<F>(id_of: F) -> OrderedList<F> {
    OrderedList(id_of)
}

fn changed_range<T: PartialEq>(before: &[T], after: &[T]) -> (usize, usize, usize) {
    let start = before.iter().zip(after).take_while(|(a, b)| a == b).count();
    let suffix = before[start..]
        .iter()
        .rev()
        .zip(after[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (start, before.len() - suffix, after.len() - suffix)
}

impl<T: PartialEq + Clone, F: Fn(&T) -> K + Send + Sync, K: Hash + Eq> Codec<Vec<T>, Vec<Splice<T>>>
    for OrderedList<F>
{
    fn diff(&self, before: &Vec<T>, after: &Vec<T>) -> Option<Vec<Splice<T>>> {
        let (index, end, next_end) = changed_range(before, after);
        (end != index || next_end != index).then(|| {
            vec![Splice {
                index,
                delete_count: end - index,
                insert: after[index..next_end].to_vec(),
            }]
        })
    }
    fn apply(&self, value: &Vec<T>, patch: &Vec<Splice<T>>) -> Option<Vec<T>> {
        let mut copy = value.clone();
        for op in patch {
            let end = op.index.checked_add(op.delete_count)?;
            copy.get(op.index..end)?;
            copy.splice(op.index..end, op.insert.iter().cloned());
        }
        let mut ids = HashSet::new();
        copy.iter()
            .all(|item| ids.insert((self.0)(item)))
            .then_some(copy)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextSplice {
    pub start: usize,
    pub delete_count: usize,
    pub insert: String,
}
pub struct TextCodec;
pub fn text_splice() -> TextCodec {
    TextCodec
}
impl Codec<String, TextSplice> for TextCodec {
    fn diff(&self, before: &String, after: &String) -> Option<TextSplice> {
        if before == after {
            return None;
        }
        let a: Vec<_> = before.chars().collect();
        let b: Vec<_> = after.chars().collect();
        let (start, end, next_end) = changed_range(&a, &b);
        let units = |chars: &[char]| chars.iter().map(|c| c.len_utf16()).sum();
        Some(TextSplice {
            start: units(&a[..start]),
            delete_count: units(&a[start..end]),
            insert: b[start..next_end].iter().collect(),
        })
    }
    fn apply(&self, value: &String, patch: &TextSplice) -> Option<String> {
        let mut copy: Vec<_> = value.encode_utf16().collect();
        let end = patch.start.checked_add(patch.delete_count)?;
        // Both endpoints must be scalar boundaries, even for an empty insertion.
        String::from_utf16(copy.get(..patch.start)?).ok()?;
        String::from_utf16(copy.get(end..)?).ok()?;
        copy.splice(patch.start..end, patch.insert.encode_utf16());
        String::from_utf16(&copy).ok()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node<T> {
    pub id: String,
    pub value: T,
    pub children: Vec<Node<T>>,
}
pub type Tree<T> = Vec<Node<T>>;
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TreeOp<T> {
    Insert {
        id: String,
        parent: Option<String>,
        index: usize,
        value: T,
    },
    Remove {
        id: String,
    },
    Update {
        id: String,
        value: T,
    },
    Move {
        id: String,
        parent: Option<String>,
        index: usize,
    },
}
pub struct TreeCodec;
pub fn tree_patch() -> TreeCodec {
    TreeCodec
}

fn locate<T>(nodes: &[Node<T>], id: &str) -> Option<Vec<usize>> {
    for (i, n) in nodes.iter().enumerate() {
        if n.id == id {
            return Some(vec![i]);
        }
        if let Some(mut path) = locate(&n.children, id) {
            path.insert(0, i);
            return Some(path);
        }
    }
    None
}
fn children<'a, T>(mut tree: &'a mut Tree<T>, path: &[usize]) -> Option<&'a mut Tree<T>> {
    for &index in path {
        tree = &mut tree.get_mut(index)?.children
    }
    Some(tree)
}
fn siblings<'a, T>(tree: &'a mut Tree<T>, parent: &Option<String>) -> Option<&'a mut Tree<T>> {
    let path = match parent {
        None => vec![],
        Some(id) => locate(tree, id)?,
    };
    children(tree, &path)
}
fn take_node<T>(tree: &mut Tree<T>, id: &str) -> Option<Node<T>> {
    let path = locate(tree, id)?;
    let (last, rest) = path.split_last()?;
    Some(children(tree, rest)?.remove(*last))
}
fn edit<T: Clone>(tree: &mut Tree<T>, op: &TreeOp<T>) -> Option<()> {
    match op {
        TreeOp::Remove { id } => {
            take_node(tree, id)?;
        }
        TreeOp::Update { id, value } => {
            let path = locate(tree, id)?;
            let (last, rest) = path.split_last()?;
            children(tree, rest)?[*last].value = value.clone();
        }
        TreeOp::Insert {
            id,
            parent,
            index,
            value,
        } => {
            if locate(tree, id).is_some() {
                return None;
            }
            let list = siblings(tree, parent)?;
            if *index > list.len() {
                return None;
            }
            list.insert(
                *index,
                Node {
                    id: id.clone(),
                    value: value.clone(),
                    children: vec![],
                },
            );
        }
        TreeOp::Move { id, parent, index } => {
            let node = take_node(tree, id)?;
            // A descendant of the detached node is no longer a valid parent.
            let list = siblings(tree, parent)?;
            if *index > list.len() {
                return None;
            }
            list.insert(*index, node);
        }
    }
    Some(())
}
fn walk<'a, T>(
    nodes: &'a [Node<T>],
    parent: Option<&'a str>,
    out: &mut Vec<(Option<&'a str>, usize, &'a Node<T>)>,
) {
    for (i, n) in nodes.iter().enumerate() {
        out.push((parent, i, n));
        walk(&n.children, Some(&n.id), out)
    }
}
impl<T: Clone + PartialEq> Codec<Tree<T>, Vec<TreeOp<T>>> for TreeCodec {
    fn diff(&self, before: &Tree<T>, after: &Tree<T>) -> Option<Vec<TreeOp<T>>> {
        if before == after {
            return None;
        }
        let mut work = before.clone();
        let mut ops = Vec::new();
        let mut target = vec![];
        walk(after, None, &mut target);
        let parents: HashMap<_, _> = target
            .iter()
            .map(|(parent, _, n)| (n.id.as_str(), *parent))
            .collect();
        if parents.len() != target.len() {
            return None;
        }
        for (parent, target_index, n) in target {
            let destination = parent.map(str::to_owned);
            let list = siblings(&mut work, &destination)?;
            // Only surviving siblings of this parent determine the final order.
            // The wire operation still uses an index in the current working tree.
            let index = list
                .iter()
                .enumerate()
                .filter(|(_, child)| parents.get(child.id.as_str()) == Some(&parent))
                .nth(target_index)
                .map_or(list.len(), |(i, _)| i);
            let in_place = list.get(index).is_some_and(|child| child.id == n.id);
            let parent = destination;
            let id = n.id.clone();
            let mut changes = vec![];
            match locate(&work, &id) {
                None => changes.push(TreeOp::Insert {
                    id,
                    parent,
                    index,
                    value: n.value.clone(),
                }),
                Some(path) => {
                    let (last, rest) = path.split_last()?;
                    if children(&mut work, rest)?[*last].value != n.value {
                        changes.push(TreeOp::Update {
                            id: id.clone(),
                            value: n.value.clone(),
                        })
                    }
                    if !in_place {
                        changes.push(TreeOp::Move { id, parent, index })
                    }
                }
            }
            for op in changes {
                edit(&mut work, &op)?;
                ops.push(op)
            }
        }
        let mut original = vec![];
        walk(before, None, &mut original);
        for (_, _, n) in original {
            if !parents.contains_key(n.id.as_str()) && locate(&work, &n.id).is_some() {
                let op = TreeOp::Remove { id: n.id.clone() };
                edit(&mut work, &op)?;
                ops.push(op)
            }
        }
        Some(ops)
    }
    fn apply(&self, value: &Tree<T>, patch: &Vec<TreeOp<T>>) -> Option<Tree<T>> {
        let mut all = vec![];
        walk(value, None, &mut all);
        let mut ids = HashSet::new();
        if !all.iter().all(|(_, _, n)| ids.insert(&n.id)) {
            return None;
        }
        let mut copy = value.clone();
        for op in patch {
            edit(&mut copy, op)?
        }
        Some(copy)
    }
}
