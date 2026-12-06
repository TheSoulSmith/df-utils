use std::collections::BTreeMap;

use crossbeam_queue::SegQueue;
use serde_json::{Value, json};

use crate::{
    compiler_backend::internals::GlobalInternals,
    low::raw::{ActionCall, CallFunc, Chunk, FunctionParameter, Header, ParameterType},
};

pub struct FlowGraph {
    nodes: Vec<FlowGraphNode>,
    chunks: Vec<(Vec<Value>, usize)>,
}

#[derive(Clone)]
pub struct FlowGraphNode {
    id: usize,
    t: FlowGraphNodeType,
    size: usize,
    io: BTreeMap<String, ParameterType>,
}

#[derive(Clone, Debug, PartialEq)]
enum FlowGraphNodeType {
    Chunks(Vec<usize>),
    Sequence(Vec<usize>),
    Condition(ActionCall, Vec<usize>),
    ConditionElse(ActionCall, Vec<usize>, Vec<usize>),
    Repeat(ActionCall, Vec<usize>),
}

impl FlowGraph {
    pub(crate) fn new(
        chunks: SegQueue<(Vec<Value>, usize)>,
        nodes: SegQueue<FlowGraphNode>,
    ) -> Self {
        let mut chunk_vec: Vec<_> = chunks.into_iter().collect();
        chunk_vec.sort_by_key(|(_, id)| *id);
        let mut node_vec: Vec<_> = nodes.into_iter().collect();
        node_vec.sort_by_key(|node| node.id);
        Self {
            nodes: node_vec,
            chunks: chunk_vec,
        }
    }

    pub fn stitch(&self, header: Header, node_id: usize) -> Result<String, String> {
        let mut output = vec![match header.to_value() {
            Ok(v) => v,
            Err(_) => return Err("Could not compile header".to_string()),
        }];
        self.stitch_helper(node_id, &mut output)?;
        let json = match serde_json::to_vec(&output) {
            Ok(v) => v,
            Err(e) => return Err(format!("{}\nat conversion of value to json", e)),
        };
        let mut encoder = flate2::GzBuilder::new()
            .mtime(0)
            .operating_system(255)
            .write(Vec::new(), flate2::Compression::default());
        match std::io::Write::write_all(&mut encoder, &json) {
            Ok(_) => {}
            Err(e) => return Err(format!("{}\nat gzip encoder writing", e)),
        };
        use base64::Engine;
        Ok(
            base64::engine::general_purpose::STANDARD.encode(match encoder.finish() {
                Ok(v) => v,
                Err(e) => return Err(format!("{}\nat base64 encoding", e)),
            }),
        )
    }

    fn stitch_helper(&self, node_id: usize, output: &mut Vec<Value>) -> Result<(), String> {
        match self.nodes.get(
            match self
                .nodes
                .binary_search_by_key(&node_id, |check_node| check_node.id)
            {
                Ok(t) => t,
                Err(_) => {
                    return Err(format!(
                        "Flow Graph Stitcher Node {} was never submitted",
                        node_id
                    ));
                }
            },
        ) {
            None => Err(format!(
                "Flow Graph Stitcher Node {} was never submitted",
                node_id
            )),
            Some(FlowGraphNode { id: _, t, .. }) => match t {
                FlowGraphNodeType::Chunks(chunks) => {
                    for chunk in chunks {
                        self.stitch_chunk(*chunk, output)?;
                    }
                    Ok(())
                }
                FlowGraphNodeType::Sequence(nodes) => {
                    for node_id in nodes {
                        self.stitch_helper(*node_id, output)?;
                    }
                    Ok(())
                }
                FlowGraphNodeType::Condition(cond, nodes) => {
                    output.push(cond.to_value());
                    output.push(bracket("open", "norm"));
                    for node_id in nodes {
                        self.stitch_helper(*node_id, output)?;
                    }
                    output.push(bracket("close", "norm"));
                    Ok(())
                }
                FlowGraphNodeType::ConditionElse(cond, nodes, else_nodes) => {
                    output.push(cond.to_value());
                    output.push(bracket("open", "norm"));
                    for node_id in nodes {
                        self.stitch_helper(*node_id, output)?;
                    }
                    output.push(bracket("close", "norm"));
                    output.push(json!({"id": "block", "block": "else"}));
                    output.push(bracket("open", "norm"));
                    for node_id in else_nodes {
                        self.stitch_helper(*node_id, output)?;
                    }
                    output.push(bracket("close", "norm"));
                    Ok(())
                }
                FlowGraphNodeType::Repeat(cond, nodes) => {
                    output.push(cond.to_value());
                    output.push(bracket("open", "repeat"));
                    for node_id in nodes {
                        self.stitch_helper(*node_id, output)?;
                    }
                    output.push(bracket("close", "repeat"));
                    Ok(())
                }
            },
        }
    }

    fn stitch_chunk(&self, chunk_id: usize, output: &mut Vec<Value>) -> Result<(), String> {
        match self.chunks.get(
            match self.chunks.binary_search_by_key(&chunk_id, |(_, id)| *id) {
                Ok(index) => index,
                Err(_) => {
                    return Err(format!("Chunk {} was never submitted", chunk_id));
                }
            },
        ) {
            None => Err(format!("Chunk {} was never submitted", chunk_id)),
            Some((compiled, _)) => {
                output.append(&mut compiled.clone());
                Ok(())
            }
        }
    }
}

impl FlowGraphNode {
    pub fn chunks(internals: &GlobalInternals, chunks: &[&Chunk]) -> Result<Self, String> {
        let max_len = internals.max_len();
        let mut chunks: Vec<_> = chunks.iter().map(|chunk| (*chunk).clone()).collect();
        if let Some(chunk) = chunks.iter().find(|chunk| chunk.block_count() > max_len) {
            return Err(format!(
                "Single chunk is too long for stitching ({} > {})",
                chunk.block_count(),
                max_len
            ));
        }

        loop {
            let sizes: Vec<_> = chunks.iter().map(Chunk::block_count).collect();
            let size = checked_total(&sizes)?;
            if size <= max_len {
                return Self::chunks_unchecked(internals, &chunks);
            }

            let (start, end) = choose_proxy_range(&sizes, max_len).ok_or_else(|| {
                "Unable to reduce chunks under the stitching size limit".to_string()
            })?;
            let body = Self::chunks_unchecked(internals, &chunks[start..=end])?;
            let (proxy_chunk, _) = Self::make_proxy(internals, body)?;
            chunks.splice(start..=end, std::iter::once(proxy_chunk));
        }
    }

    fn chunks_unchecked(internals: &GlobalInternals, chunks: &[Chunk]) -> Result<Self, String> {
        let size = checked_total(&chunks.iter().map(Chunk::block_count).collect::<Vec<_>>())?;
        let mut io = BTreeMap::new();
        for chunk in chunks {
            merge_io(&mut io, &chunk.io);
        }
        Ok(Self {
            id: internals.mangle_graph_node(),
            t: FlowGraphNodeType::Chunks(chunks.iter().map(Chunk::id).collect()),
            size,
            io,
        })
    }

    pub fn sequence(
        internals: &GlobalInternals,
        sequence: &[&FlowGraphNode],
    ) -> Result<Self, String> {
        let sequence = Self::fit_sequence(
            internals,
            sequence.iter().map(|node| (**node).clone()).collect(),
            internals.max_len(),
        )?;
        Self::sequence_unchecked(internals, &sequence)
    }

    fn sequence_unchecked(
        internals: &GlobalInternals,
        sequence: &[FlowGraphNode],
    ) -> Result<Self, String> {
        let size = checked_total(&sequence.iter().map(|node| node.size).collect::<Vec<_>>())?;
        let mut io = BTreeMap::new();
        for node in sequence {
            merge_io(&mut io, &node.io);
        }
        Ok(Self {
            id: internals.mangle_graph_node(),
            t: FlowGraphNodeType::Sequence(sequence.iter().map(|node| node.id).collect()),
            size,
            io,
        })
    }

    fn fit_sequence(
        internals: &GlobalInternals,
        mut sequence: Vec<FlowGraphNode>,
        limit: usize,
    ) -> Result<Vec<FlowGraphNode>, String> {
        loop {
            let sizes: Vec<_> = sequence.iter().map(|node| node.size).collect();
            if checked_total(&sizes)? <= limit {
                return Ok(sequence);
            }

            let (start, end) =
                choose_proxy_range(&sizes, internals.max_len()).ok_or_else(|| {
                    "Unable to reduce flow graph under the stitching size limit".to_string()
                })?;
            let body = Self::sequence_unchecked(internals, &sequence[start..=end])?;
            let (_, proxy_node) = Self::make_proxy(internals, body)?;
            internals.push_node(proxy_node.clone());
            sequence.splice(start..=end, std::iter::once(proxy_node));
        }
    }

    pub fn condition(
        internals: &GlobalInternals,
        condition: ActionCall,
        sequence: &[&FlowGraphNode],
    ) -> Result<Self, String> {
        let sequence = Self::fit_sequence(
            internals,
            sequence.iter().map(|node| (*node).clone()).collect(),
            internals.max_len() - 2,
        )?;
        let size = 2 + checked_total(&sequence.iter().map(|node| node.size).collect::<Vec<_>>())?;
        let mut io = action_io(&condition);
        for node in &sequence {
            merge_io(&mut io, &node.io);
        }
        Ok(Self {
            id: internals.mangle_graph_node(),
            t: FlowGraphNodeType::Condition(
                condition,
                sequence.iter().map(|node| node.id).collect(),
            ),
            size,
            io,
        })
    }

    pub fn condition_else(
        internals: &GlobalInternals,
        condition: ActionCall,
        sequence: &[&FlowGraphNode],
        else_sequence: &[&FlowGraphNode],
    ) -> Result<Self, String> {
        let mut sequence: Vec<_> = sequence.iter().map(|node| (**node).clone()).collect();
        let mut else_sequence: Vec<_> = else_sequence.iter().map(|node| (**node).clone()).collect();
        let limit = internals.max_len() - 4;
        loop {
            let sequence_size =
                checked_total(&sequence.iter().map(|node| node.size).collect::<Vec<_>>())?;
            let else_size = checked_total(
                &else_sequence
                    .iter()
                    .map(|node| node.size)
                    .collect::<Vec<_>>(),
            )?;
            let combined_size = sequence_size
                .checked_add(else_size)
                .ok_or_else(|| "Flow graph size overflow".to_string())?;
            if combined_size <= limit {
                let mut io = action_io(&condition);
                for node in sequence.iter().chain(&else_sequence) {
                    merge_io(&mut io, &node.io);
                }
                return Ok(Self {
                    id: internals.mangle_graph_node(),
                    t: FlowGraphNodeType::ConditionElse(
                        condition,
                        sequence.iter().map(|node| node.id).collect(),
                        else_sequence.iter().map(|node| node.id).collect(),
                    ),
                    size: 4 + combined_size,
                    io,
                });
            }

            let target = if sequence_size >= else_size {
                &mut sequence
            } else {
                &mut else_sequence
            };
            if !Self::compress_sequence_once(internals, target)? {
                return Err(
                    "Unable to reduce flow graph under the stitching size limit".to_string()
                );
            }
        }
    }

    fn compress_sequence_once(
        internals: &GlobalInternals,
        sequence: &mut Vec<FlowGraphNode>,
    ) -> Result<bool, String> {
        let sizes: Vec<_> = sequence.iter().map(|node| node.size).collect();
        let Some((start, end)) = choose_proxy_range(&sizes, internals.max_len()) else {
            return Ok(false);
        };
        let body = Self::sequence_unchecked(internals, &sequence[start..=end])?;
        let (_, proxy_node) = Self::make_proxy(internals, body)?;
        internals.push_node(proxy_node.clone());
        sequence.splice(start..=end, std::iter::once(proxy_node));
        Ok(true)
    }

    pub fn repeat(
        internals: &GlobalInternals,
        condition: ActionCall,
        sequence: &[&FlowGraphNode],
    ) -> Result<Self, String> {
        let sequence = Self::fit_sequence(
            internals,
            sequence.iter().map(|node| (**node).clone()).collect(),
            internals.max_len() - 2,
        )?;
        let size = 2 + checked_total(&sequence.iter().map(|node| node.size).collect::<Vec<_>>())?;
        let mut io = action_io(&condition);
        for node in &sequence {
            merge_io(&mut io, &node.io);
        }
        Ok(Self {
            id: internals.mangle_graph_node(),
            t: FlowGraphNodeType::Repeat(condition, sequence.iter().map(|node| node.id).collect()),
            size,
            io,
        })
    }

    fn make_proxy(internals: &GlobalInternals, body: Self) -> Result<(Chunk, Self), String> {
        let fn_name = internals.mangle_func_name();
        let parameters: Vec<_> = body
            .io
            .iter()
            .map(|(name, ty)| FunctionParameter::new(name, *ty))
            .collect();
        let header = Header::function_with_parameters(fn_name.clone(), true, parameters.clone())
            .map_err(|e| format!("{}\nat proxy function header creation", e))?;
        let call = ActionCall::from_action(CallFunc::Dynamic {
            name: fn_name,
            params: parameters.iter().cloned().map(Into::into).collect(),
            tags: (),
        })
        .map_err(|e| format!("{}\nat proxy function call", e))?;

        let mut chunk = Chunk::new(internals);
        chunk.io = body.io.clone();
        chunk.push(call);
        let call_node = Self {
            id: internals.mangle_graph_node(),
            t: FlowGraphNodeType::Chunks(vec![chunk.id()]),
            size: 1,
            io: body.io.clone(),
        };
        let body_id = body.id;
        internals.push_node(body);
        internals.stitch(header, body_id);
        internals.push_chunk(
            chunk.clone(),
            "Flow graph proxy for line length reduction".to_string(),
        );
        Ok((chunk, call_node))
    }
}

fn checked_total(sizes: &[usize]) -> Result<usize, String> {
    sizes.iter().try_fold(0usize, |total, size| {
        total
            .checked_add(*size)
            .ok_or_else(|| "Flow graph size overflow".to_string())
    })
}

fn choose_proxy_range(sizes: &[usize], max_len: usize) -> Option<(usize, usize)> {
    let mut best = None;
    let mut best_size = 0;
    for start in 0..sizes.len() {
        let mut size = 0usize;
        for (offset, item_size) in sizes[start..].iter().enumerate() {
            size = size.checked_add(*item_size)?;
            if size > max_len {
                break;
            }
            let end = start + offset;
            if size > 1 && (end > start || sizes[start] > 1) && size > best_size {
                best = Some((start, end));
                best_size = size;
            }
        }
    }
    best
}

fn merge_io(
    target: &mut BTreeMap<String, ParameterType>,
    source: &BTreeMap<String, ParameterType>,
) {
    for (name, ty) in source {
        target
            .entry(name.clone())
            .and_modify(|existing| {
                if *existing == ParameterType::Any {
                    *existing = *ty;
                } else if *ty != ParameterType::Any && *existing != *ty {
                    *existing = ParameterType::Any;
                }
            })
            .or_insert(*ty);
    }
}

fn action_io(action: &ActionCall) -> BTreeMap<String, ParameterType> {
    fn collect(value: &Value, io: &mut BTreeMap<String, ParameterType>) {
        match value {
            Value::Array(values) => values.iter().for_each(|value| collect(value, io)),
            Value::Object(object) => {
                if object.get("scope").and_then(Value::as_str) == Some("line")
                    && let Some(name) = object.get("name").and_then(Value::as_str)
                {
                    io.entry(name.to_string()).or_insert(ParameterType::Any);
                }
                object.values().for_each(|value| collect(value, io));
            }
            _ => {}
        }
    }

    let mut io = BTreeMap::new();
    collect(&action.to_value(), &mut io);
    io
}

fn bracket(direct: &str, kind: &str) -> Value {
    json!({"id": "bracket", "direct": direct, "type": kind})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler_backend::internals::PlotSize;

    fn internals() -> GlobalInternals {
        GlobalInternals::new(1, PlotSize::Default)
    }

    fn call(name: &str) -> ActionCall {
        ActionCall::from_action(CallFunc::Dynamic {
            name: name.to_string(),
            params: Vec::new(),
            tags: (),
        })
        .unwrap()
    }

    fn nodes(count: usize) -> Vec<FlowGraphNode> {
        (0..count)
            .map(|id| FlowGraphNode {
                id: id + 1000,
                t: FlowGraphNodeType::Chunks(Vec::new()),
                size: 1,
                io: BTreeMap::new(),
            })
            .collect()
    }

    #[test]
    fn chunks_proxy_groups_of_small_chunks() {
        let internals = internals();
        let action = call("test");
        let mut chunks = Vec::new();
        for _ in 0..26 {
            let mut chunk = Chunk::new(&internals);
            chunk.push(action.clone());
            chunks.push(chunk);
        }
        let references: Vec<_> = chunks.iter().collect();

        let node = FlowGraphNode::chunks(&internals, &references).unwrap();

        assert!(node.size <= internals.max_len());
        assert_eq!(node.size, 2);
    }

    #[test]
    fn all_node_constructors_keep_their_size_under_the_limit() {
        let internals = internals();
        let children = nodes(30);
        let references: Vec<_> = children.iter().collect();

        let sequence = FlowGraphNode::sequence(&internals, &references).unwrap();
        let condition =
            FlowGraphNode::condition(&internals, call("condition"), &references).unwrap();
        let condition_else = FlowGraphNode::condition_else(
            &internals,
            call("condition_else"),
            &references[..15],
            &references[15..],
        )
        .unwrap();
        let repeat = FlowGraphNode::repeat(&internals, call("repeat"), &references).unwrap();

        for node in [sequence, condition, condition_else, repeat] {
            assert!(node.size <= internals.max_len());
        }
    }

    #[test]
    fn chunks_reject_a_single_chunk_over_the_limit() {
        let internals = internals();
        let action = call("test");
        let mut chunk = Chunk::new(&internals);
        for _ in 0..internals.max_len() + 1 {
            chunk.push(action.clone());
        }

        assert!(FlowGraphNode::chunks(&internals, &[&chunk]).is_err());
    }
}
