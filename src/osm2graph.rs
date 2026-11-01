use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;

use anyhow::Result;
use geo::{ConvexHull, Coord, Geometry, GeometryCollection, LineString, Point, Polygon};
use log::{info, warn};
use osm_reader::{Element, NodeID, OsmID, RelationID, WayID};

use crate::{Mercator, Tags};

/// Don't use this as a final structure, just an intermediate helper for splitting OSM ways into
/// edges
#[derive(Clone)]
pub struct Graph {
    pub edges: BTreeMap<EdgeID, Edge>,
    /// Nodes in the graph sense, not OSM, though they happen to correspond to one OSM node
    // TODO Rename, but don't be confusing
    pub intersections: BTreeMap<IntersectionID, Intersection>,
    /// Record every OSM node that winds up on each split edge
    /// TODO Maybe remove in favor of node_ids on Edge
    pub node_to_edge: HashMap<NodeID, EdgeID>,
    /// WG84 points
    pub node_to_pt: HashMap<NodeID, Coord>,
    // All geometry is stored in world-space
    pub mercator: Mercator,
    pub boundary_polygon: Polygon,
    /// Seconds since the epoch, representing how recent the OSM data is
    pub timestamp: Option<i64>,
}

// These don't represent array indices / ordering
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub struct EdgeID(pub usize);
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub struct IntersectionID(pub usize);

#[derive(Clone)]
pub struct Edge {
    pub id: EdgeID,
    pub src: IntersectionID,
    pub dst: IntersectionID,

    pub osm_way: WayID,
    pub osm_node1: NodeID,
    pub osm_node2: NodeID,
    pub osm_tags: Tags,

    pub node_ids: Vec<NodeID>,

    pub linestring: LineString,
}

#[derive(Clone)]
pub struct Intersection {
    pub id: IntersectionID,
    pub edges: Vec<EdgeID>,

    pub osm_node: NodeID,

    pub point: Point,
}

/// A scraped OSM way
#[derive(Clone)]
pub struct Way {
    pub id: WayID,
    pub node_ids: Vec<NodeID>,
    pub tags: Tags,
}

/// Note this doesn't expose everything from osm_reader (relations, version) and transforms some
/// data
pub trait OsmReader {
    fn node(&mut self, id: NodeID, pt: Coord, tags: Tags);
    fn way(
        &mut self,
        id: WayID,
        node_ids: &Vec<NodeID>,
        node_mapping: &HashMap<NodeID, Coord>,
        tags: &Tags,
    );
    fn relation(&mut self, id: RelationID, members: &Vec<(String, OsmID)>, tags: &Tags);
}

/// Ignores everything
pub struct NullReader;

impl OsmReader for NullReader {
    fn node(&mut self, _: NodeID, _: Coord, _: Tags) {}
    fn way(&mut self, _: WayID, _: &Vec<NodeID>, _: &HashMap<NodeID, Coord>, _: &Tags) {}
    fn relation(&mut self, _: RelationID, _: &Vec<(String, OsmID)>, _: &Tags) {}
}

impl Graph {
    pub fn new<KeepEdge: Fn(&Tags) -> bool, R: OsmReader>(
        input_bytes: &[u8],
        keep_edge: KeepEdge,
        reader: &mut R,
    ) -> Result<Self> {
        let (node_mapping, highways, timestamp) = Self::scrape_osm(input_bytes, keep_edge, reader)?;
        Ok(Self::from_scraped_osm(
            node_mapping,
            highways,
            timestamp,
            BTreeSet::new(),
        ))
    }

    /// Returns (node_mapping, ways, timestamp). Use this instead of `new` if you want to modify
    /// the parsed OSM before turning into a graph.
    pub fn scrape_osm<KeepEdge: Fn(&Tags) -> bool, R: OsmReader>(
        input_bytes: &[u8],
        keep_edge: KeepEdge,
        reader: &mut R,
    ) -> Result<(HashMap<NodeID, Coord>, Vec<Way>, Option<i64>)> {
        info!("Parsing {} bytes of OSM data", input_bytes.len());
        Self::scrape_osm_with(|cb| osm_reader::parse(input_bytes, cb), keep_edge, reader)
    }

    /// Like `scrape_osm`, but streams from a reader. The input must be PBF.
    pub fn scrape_osm_pbf_reader<KeepEdge: Fn(&Tags) -> bool, R: OsmReader, IO: Read + Send>(
        input: IO,
        keep_edge: KeepEdge,
        reader: &mut R,
    ) -> Result<(HashMap<NodeID, Coord>, Vec<Way>, Option<i64>)> {
        Self::scrape_osm_with(
            |cb| osm_reader::parse_pbf_reader(input, cb),
            keep_edge,
            reader,
        )
    }

    fn scrape_osm_with<
        KeepEdge: Fn(&Tags) -> bool,
        R: OsmReader,
        P: FnOnce(&mut dyn FnMut(Element)) -> Result<()>,
    >(
        parse: P,
        keep_edge: KeepEdge,
        reader: &mut R,
    ) -> Result<(HashMap<NodeID, Coord>, Vec<Way>, Option<i64>)> {
        let mut timestamp = None;
        let mut node_mapping = HashMap::new();
        let mut highways = Vec::new();
        parse(&mut |elem| match elem {
            Element::Timestamp(ts) => {
                timestamp = Some(ts);
            }
            Element::Bounds { .. } => {}
            Element::Node {
                id, lon, lat, tags, ..
            } => {
                let pt = Coord { x: lon, y: lat };
                node_mapping.insert(id, pt);
                reader.node(id, pt, tags.into());
            }
            Element::Way {
                id,
                mut node_ids,
                tags,
                ..
            } => {
                let tags: Tags = tags.into();

                // TODO This sometimes happens from Overpass?
                let num = node_ids.len();
                node_ids.retain(|n| node_mapping.contains_key(n));
                if node_ids.len() != num {
                    warn!("{id} refers to nodes outside the imported area");
                }

                reader.way(id, &node_ids, &node_mapping, &tags);

                if node_ids.len() >= 2 && keep_edge(&tags) {
                    highways.push(Way { id, node_ids, tags });
                }
            }
            Element::Relation {
                id, tags, members, ..
            } => {
                reader.relation(id, &members, &tags.into());
            }
        })?;

        Ok((node_mapping, highways, timestamp))
    }

    /// force_intersections: Even if these nodes are degenerate, force them to be intersections in the graph
    pub fn from_scraped_osm(
        node_mapping: HashMap<NodeID, Coord>,
        ways: Vec<Way>,
        timestamp: Option<i64>,
        force_intersections: BTreeSet<NodeID>,
    ) -> Self {
        info!("Splitting {} ways into edges", ways.len());
        let (mut edges, mut intersections, node_to_edge) =
            split_edges(&node_mapping, ways, force_intersections);

        // TODO expensive
        let mut collection: GeometryCollection = edges
            .values()
            .map(|e| Geometry::LineString(e.linestring.clone()))
            .chain(
                intersections
                    .values()
                    .map(|i| Geometry::Point(i.point.clone())),
            )
            .collect::<Vec<_>>()
            .into();
        let mercator = Mercator::from(collection.clone()).unwrap();
        for e in edges.values_mut() {
            mercator.to_mercator_in_place(&mut e.linestring);
        }
        for i in intersections.values_mut() {
            mercator.to_mercator_in_place(&mut i.point);
        }

        mercator.to_mercator_in_place(&mut collection);
        let boundary_polygon = collection.convex_hull();

        Self {
            edges,
            intersections,
            node_to_edge,
            node_to_pt: node_mapping,
            mercator,
            boundary_polygon,
            timestamp,
        }
    }

    /// This removes the specified edges. Any nodes without any surviving edges will also be removed.
    pub fn remove_edges(&mut self, remove: BTreeSet<EdgeID>) {
        for e in remove {
            let edge = self.edges.remove(&e).unwrap();
            self.intersections
                .get_mut(&edge.src)
                .unwrap()
                .edges
                .retain(|x| *x != e);
            self.intersections
                .get_mut(&edge.dst)
                .unwrap()
                .edges
                .retain(|x| *x != e);
        }

        self.intersections.retain(|_, i| !i.edges.is_empty());

        self.node_to_edge.retain(|_, e| self.edges.contains_key(e));
    }

    /// EdgeID and IntersectionID are normally opaque, but after calling this, the IDs will
    /// represent indices into ordered lists.
    pub fn compact_ids(&mut self) {
        // First reassign IDs
        let mut edge_mapping = HashMap::new();
        let mut new_edges = BTreeMap::new();
        for (_, mut edge) in std::mem::take(&mut self.edges) {
            let old_id = edge.id;
            let new_id = EdgeID(new_edges.len());
            edge.id = new_id;
            edge_mapping.insert(old_id, new_id);
            new_edges.insert(new_id, edge);
        }

        let mut intersection_mapping = HashMap::new();
        let mut new_intersections = BTreeMap::new();
        for (_, mut intersection) in std::mem::take(&mut self.intersections) {
            let old_id = intersection.id;
            let new_id = IntersectionID(new_intersections.len());
            intersection.id = new_id;
            intersection_mapping.insert(old_id, new_id);
            new_intersections.insert(new_id, intersection);
        }

        // Then fix up references to each other
        for edge in new_edges.values_mut() {
            edge.src = intersection_mapping[&edge.src];
            edge.dst = intersection_mapping[&edge.dst];
        }
        for node in new_intersections.values_mut() {
            node.edges = node.edges.iter().map(|e| edge_mapping[e]).collect();
        }

        self.edges = new_edges;
        self.intersections = new_intersections;

        // Also fix this
        for (_, old_edge) in &mut self.node_to_edge {
            *old_edge = edge_mapping[old_edge];
        }
    }
}

fn split_edges(
    node_mapping: &HashMap<NodeID, Coord>,
    ways: Vec<Way>,
    force_intersections: BTreeSet<NodeID>,
) -> (
    BTreeMap<EdgeID, Edge>,
    BTreeMap<IntersectionID, Intersection>,
    HashMap<NodeID, EdgeID>,
) {
    // Count how many ways reference each node
    let mut node_counter: HashMap<NodeID, usize> = HashMap::new();
    for way in &ways {
        for node in &way.node_ids {
            *node_counter.entry(*node).or_insert(0) += 1;
        }
    }

    let mut node_to_edge = HashMap::new();

    // Split each way into edges
    let mut id_counter = 0;
    let mut node_to_intersection: HashMap<NodeID, IntersectionID> = HashMap::new();
    let mut intersections = BTreeMap::new();
    let mut edges = BTreeMap::new();
    for way in ways {
        let mut node1 = way.node_ids[0];
        let mut pts = Vec::new();
        let mut nodes = Vec::new();

        let num_nodes = way.node_ids.len();
        for (idx, node) in way.node_ids.into_iter().enumerate() {
            pts.push(node_mapping[&node]);
            nodes.push(node);
            // Edges start/end at intersections between two ways. The endpoints of the way also
            // count as intersections.
            let is_endpoint = idx == 0
                || idx == num_nodes - 1
                || *node_counter.get(&node).unwrap() > 1
                || force_intersections.contains(&node);
            if is_endpoint && pts.len() > 1 {
                let edge_id = EdgeID(id_counter);
                id_counter += 1;

                let mut i_ids = Vec::new();
                for (n, point) in [(node1, pts[0]), (node, *pts.last().unwrap())] {
                    let i = node_to_intersection.get(&n).cloned().unwrap_or_else(|| {
                        let i = IntersectionID(id_counter);
                        id_counter += 1;
                        intersections.insert(
                            i,
                            Intersection {
                                id: i,
                                osm_node: n,
                                point: Point(point),
                                edges: Vec::new(),
                            },
                        );
                        node_to_intersection.insert(n, i);
                        i
                    });
                    let intersection = intersections.get_mut(&i).unwrap();

                    intersection.edges.push(edge_id);
                    i_ids.push(i);
                }

                edges.insert(
                    edge_id,
                    Edge {
                        id: edge_id,
                        src: i_ids[0],
                        dst: i_ids[1],
                        osm_way: way.id,
                        osm_node1: node1,
                        osm_node2: node,
                        node_ids: nodes.clone(),
                        osm_tags: way.tags.clone(),
                        linestring: LineString::new(std::mem::take(&mut pts)),
                    },
                );
                for node in nodes.drain(..) {
                    node_to_edge.insert(node, edge_id);
                }

                // Start the next edge
                node1 = node;
                pts.push(node_mapping[&node]);
                nodes.push(node);
            }
        }
    }

    (edges, intersections, node_to_edge)
}
