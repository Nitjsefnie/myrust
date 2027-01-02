// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_xmlfunc.cc, sql/item_xmlfunc.h.

//! `ExtractValue` and `UpdateXML`. An XPath expression becomes items, in an arena of its own: it may be known only when the statement runs,
//! and the items of a statement do not change then.

use crate::item_cmpfunc::BoolTest;
use crate::item_func::*;
use crate::item_func_var::ItemFuncGetUserVar;
use crate::item_strfunc::{ItemFuncConcat, ItemFuncSubstr};
use crate::xml::{Document, Node, NodeType};
use crate::*;
use errors::*;
use handler::FieldType;
use session::{Reported, Severity, Thd};
use std::cell::RefCell;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};
use strings::{CharsetInfo, MY_CHAR_L, MY_CHAR_NMR, MY_CHAR_U, SqlString};

/// What an expression and the function it stands in, or two of its items, both see.
#[derive(Default)]
struct Shared<T>(Arc<Mutex<T>>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Shared<T> {
        Shared(self.0.clone())
    }
}

impl<T: Clone> Shared<T> {
    fn get(&self) -> T {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set(&self, value: T) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = value;
    }
}

/// `MY_XPATH_FLT`: a node, its place in its context and the size of that
#[derive(Clone, Copy)]
struct Filter {
    num: usize,
    pos: usize,
    size: usize,
}

/// The subclasses of `Item_nodeset_func`. Those with an axis take the nodes of their argument.
#[derive(Clone)]
enum NodesetKind {
    Rootelement,
    Union,
    Axis(Axis, Vec<u8>),
    /// Those of the first argument for which the second is true, or whose number it gives.
    Predicate(Shared<Option<Filter>>),
    Elementbyindex(Shared<Option<Filter>>),
    ContextCache(Shared<Option<Filter>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Axis {
    Ancestor,
    AncestorOrSelf,
    Attribute,
    Child,
    Descendant,
    DescendantOrSelf,
    Parent,
    SelfNode,
}

/// `Item_nodeset_func`
#[derive(Clone)]
struct ItemNodesetFunc {
    kind: NodesetKind,
    xml: Shared<Arc<Document>>,
}

/// The nodes that an item of this kind gives.
fn val_nodeset(cx: &mut EvalContext, id: ItemId) -> Result<Vec<Filter>, Reported> {
    let items = cx.items;
    let func = nodeset_func(items, id).expect("the parser asked for nodes");
    match &items[id].kind {
        ItemKind::Func(f) => func.val_nodeset(cx, &f.args),
        _ => unreachable!("only a function gives nodes"),
    }
}

/// The item, if its type is `XPATH_NODESET_ITEM`.
fn nodeset_func(items: &Items, id: ItemId) -> Option<&ItemNodesetFunc> {
    match &items[id].kind {
        ItemKind::Func(f) => f.imp.as_any().downcast_ref(),
        _ => None,
    }
}

impl ItemNodesetFunc {
    fn val_nodeset(&self, cx: &mut EvalContext, args: &[ItemId]) -> Result<Vec<Filter>, Reported> {
        let filter = |num, pos| Filter { num, pos, size: 0 };
        let xml = self.xml.get();
        // The nodes that are marked, in the order of the document.
        let active = |is_active: Vec<bool>| (0..is_active.len()).filter(move |i| is_active[*i]);
        let mut nodeset = Vec::new();
        match &self.kind {
            NodesetKind::Rootelement => nodeset.push(filter(0, 0)),
            NodesetKind::ContextCache(element) => nodeset.extend(element.get()),
            NodesetKind::Union => {
                let mut both = vec![false; xml.nodes.len()];
                for &arg in args {
                    val_nodeset(cx, arg)?.iter().for_each(|flt| both[flt.num] = true);
                }
                nodeset.extend(active(both).enumerate().map(|(pos, i)| filter(i, pos)));
            }
            NodesetKind::Axis(axis, name) => {
                let valid = |num: usize| name[0] == b'*' || *name == xml.text_of(&xml.nodes[num]);
                let found = val_nodeset(cx, args[0])?;
                let below = |num: usize, kind: NodeType, only_children: bool| {
                    let nodes = xml.below(num).filter(move |(_, n)| n.kind == kind);
                    let nodes = nodes.filter(move |(_, n)| !only_children || n.parent == num);
                    nodes.map(|(i, _)| i).filter(|i| valid(*i))
                };
                let parents = matches!(axis, Axis::Ancestor | Axis::AncestorOrSelf | Axis::Parent);
                let mut is_active = vec![false; if parents { xml.nodes.len() } else { 0 }];
                let mut count = 0;
                for flt in found {
                    let with_self = matches!(axis, Axis::AncestorOrSelf | Axis::DescendantOrSelf | Axis::SelfNode)
                        && valid(flt.num);
                    match axis {
                        Axis::SelfNode => nodeset.extend(with_self.then(|| filter(flt.num, 0))),
                        Axis::Child | Axis::Attribute | Axis::Descendant | Axis::DescendantOrSelf => {
                            let kind = if *axis == Axis::Attribute {
                                NodeType::Attr
                            } else {
                                NodeType::Tag
                            };
                            let only_children = matches!(axis, Axis::Child | Axis::Attribute);
                            let nodes = with_self.then_some(flt.num).into_iter();
                            let nodes = nodes.chain(below(flt.num, kind, only_children));
                            nodeset.extend(nodes.enumerate().map(|(pos, i)| filter(i, pos)));
                        }
                        Axis::Parent => {
                            let parent = xml.nodes[flt.num].parent;
                            is_active[parent] |= flt.num != 0 && valid(parent);
                        }
                        Axis::Ancestor | Axis::AncestorOrSelf => {
                            if with_self {
                                is_active[flt.num] = true;
                                count += 1;
                            }
                            let mut j = xml.nodes[flt.num].parent;
                            while xml.nodes[j].parent != j {
                                if flt.num != 0 && valid(j) {
                                    is_active[j] = true;
                                    count += 1;
                                }
                                j = xml.nodes[j].parent;
                            }
                        }
                    }
                }
                let places = active(is_active).enumerate();
                match axis {
                    Axis::Parent => nodeset.extend(places.map(|(pos, i)| filter(i, pos))),
                    // The nearest one is the first.
                    _ => nodeset.extend(places.map(|(pos, i)| filter(i, count - pos - 1))),
                }
            }
            NodesetKind::Predicate(context) | NodesetKind::Elementbyindex(context) => {
                let found = val_nodeset(cx, args[0])?;
                let size = found.len();
                for flt in found {
                    context.set(Some(Filter { size, ..flt }));
                    let value = cx.val_int(args[1])?.unwrap_or(0);
                    let is_good = match &self.kind {
                        NodesetKind::Predicate(_) => value != 0,
                        // The number is one of 32 bits.
                        _ => usize::try_from(i64::from(value as i32) - 1).is_ok_and(|index| index == flt.pos),
                    };
                    if is_good {
                        nodeset.push(filter(flt.num, nodeset.len()));
                    }
                }
            }
        }
        Ok(nodeset)
    }
}

impl FuncImpl for ItemNodesetFunc {
    fn func_name(&self) -> &'static str {
        "nodeset"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();
    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, me: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        me.set_data_type_string_32(MAX_BLOB_WIDTH);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let xml = self.xml.get();
        let mut is_active = vec![false; xml.nodes.len()];
        for flt in self.val_nodeset(cx, args)? {
            for (i, node) in xml.below(flt.num) {
                is_active[i] |= node.parent == flt.num && node.kind == NodeType::Text;
            }
        }
        out.copy_from(b"", me.collation.collation);
        for (node, _) in xml.nodes.iter().zip(is_active).filter(|(_, is_active)| *is_active) {
            if !out.is_empty() {
                out.as_mut_vec().push(b' ');
            }
            out.as_mut_vec().extend_from_slice(xml.text_of(node));
        }
        Ok(Some(()))
    }
}

/// `MAX_BLOB_WIDTH`, in characters
const MAX_BLOB_WIDTH: u32 = 1 << 24;

/// The functions of XPath that are none of SQL.
#[derive(Clone)]
enum XpathFunc {
    /// `Item_xpath_cast_bool`: one node, or a number other than 0
    CastBool,
    Position,
    Count,
    /// `Item_nodeset_to_const_comparator`: whether the second argument is true for the text of any node of the first. It reads the text here.
    Compare(Shared<Vec<u8>>, Shared<Arc<Document>>),
}

impl FuncImpl for XpathFunc {
    fn func_name(&self) -> &'static str {
        match self {
            XpathFunc::CastBool => "xpath_cast_bool",
            XpathFunc::Position => "xpath_position",
            XpathFunc::Count => "xpath_count",
            XpathFunc::Compare(..) => "xpath_nodeset_to_const_comparator",
        }
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();
    fn is_bool_func(&self) -> bool {
        matches!(self, XpathFunc::CastBool | XpathFunc::Compare(..))
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, me: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        if !self.is_bool_func() {
            me.set_data_type_string(10);
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        if let XpathFunc::CastBool = self
            && nodeset_func(cx.items, args[0]).is_none()
        {
            return Ok(Some(cx.val_real(args[0])?.is_some_and(|v| v != 0.0).into()));
        }
        let nodes = val_nodeset(cx, args[0])?;
        let only = match nodes[..] {
            [only] => Some(only),
            _ => None,
        };
        Ok(Some(match self {
            XpathFunc::CastBool => only.is_some().into(),
            XpathFunc::Position => only.map_or(0, |flt| flt.pos as i64 + 1),
            XpathFunc::Count => match only {
                Some(flt) if flt.size > 0 => flt.size as i64,
                _ => nodes.len() as i64,
            },
            XpathFunc::Compare(text, xml) => {
                let xml = xml.get();
                for flt in nodes {
                    for found in xml.texts(flt.num) {
                        text.set(found.to_vec());
                        if cx.val_int(args[1])?.is_some_and(|v| v != 0) {
                            return Ok(Some(1));
                        }
                    }
                }
                0
            }
        }))
    }
}

/// `Item_xpath_cast_number`, and with a document `Item_func_xpath_sum`
#[derive(Clone)]
struct XpathNumber(Option<Shared<Arc<Document>>>);

impl FuncImpl for XpathNumber {
    fn func_name(&self) -> &'static str {
        if self.0.is_some() {
            "xpath_sum"
        } else {
            "xpath_cast_number"
        }
    }
    fn base(&self) -> Base {
        Base::Real
    }
    crate::func_boilerplate!();
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let Some(xml) = &self.0 else {
            return Ok(Some(cx.val_real(args[0])?.unwrap_or(0.0)));
        };
        let xml = xml.get();
        let mut sum = 0.0;
        for flt in val_nodeset(cx, args[0])? {
            let numbers = xml.texts(flt.num).map(|text| me.collation.collation.strntod(text));
            sum += numbers.filter(|n| n.error == 0).map(|n| n.value).sum::<f64>();
        }
        Ok(Some(sum))
    }
}

/// The text of a node, where a comparison has it as an operand (`fake`).
#[derive(Clone)]
struct XpathText(Shared<Vec<u8>>, &'static CharsetInfo);

impl FuncImpl for XpathText {
    fn func_name(&self) -> &'static str {
        "xpath_text"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();
    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, me: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        me.collation = DTCollation::new(self.1, Derivation::Coercible);
        me.set_data_type_string_32(MAX_BLOB_WIDTH);
        Ok(())
    }
    fn str_op(&self, _: &mut EvalContext, _: &ItemBase, _: &[ItemId], out: &mut SqlString) -> Val<()> {
        out.copy_from(&self.0.get(), self.1);
        Ok(Some(()))
    }
}

/// The signs of an expression (`MY_XPATH_LEX_…`)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Term {
    Sign(u8),
    Digits,
    Ident,
    String,
    Error,
    Eof,
    And,
    Or,
    Div,
    Mod,
    Func,
    Nodetype,
    Axis,
}

#[derive(Clone, Copy, Debug)]
struct Lex {
    term: Term,
    beg: usize,
    end: usize,
}

/// `MY_XPATH_FUNC`, without those that are not made (`name()`, `lang()` and the like): the name and how many arguments.
const FUNCTIONS: &[(&str, usize, usize)] = &[
    ("sum", 1, 1),
    ("not", 1, 1),
    ("last", 0, 0),
    ("true", 0, 0),
    ("count", 1, 1),
    ("false", 0, 0),
    ("floor", 1, 1),
    ("round", 1, 1),
    ("concat", 2, 255),
    ("number", 0, 1),
    ("boolean", 1, 1),
    ("ceiling", 1, 1),
    ("position", 0, 0),
    ("contains", 2, 2),
    ("substring", 2, 3),
    ("string-length", 0, 1),
];

const AXES: &[(&str, Axis)] = &[
    ("ancestor", Axis::Ancestor),
    ("ancestor-or-self", Axis::AncestorOrSelf),
    ("attribute", Axis::Attribute),
    ("child", Axis::Child),
    ("descendant", Axis::Descendant),
    ("descendant-or-self", Axis::DescendantOrSelf),
    ("parent", Axis::Parent),
    ("self", Axis::SelfNode),
    // These are read as `child`.
    ("following", Axis::Child),
    ("following-sibling", Axis::Child),
    ("namespace", Axis::Child),
    ("preceding", Axis::Child),
    ("preceding-sibling", Axis::Child),
];

/// `MY_XPATH`. What MySQL's functions return as 0 is `None`: it does not stand there.
struct Xpath<'a, 'b> {
    cx: &'a mut ResolveContext<'b>,
    text: &'a [u8],
    cs: &'static CharsetInfo,
    xml: Shared<Arc<Document>>,
    lasttok: Lex,
    prevtok: Lex,
    axis: Axis,
    func: usize,
    item: ItemId,
    context: Option<ItemId>,
    rootelement: ItemId,
    error: bool,
    /// An error that has its own message
    raised: Option<Reported>,
}

type Found = Option<()>;

impl Xpath<'_, '_> {
    fn add(&mut self, imp: impl FuncImpl + 'static, args: impl IntoIterator<Item = ItemId>) -> ItemId {
        self.cx.items.add(Item::func(Box::new(imp), args))
    }

    fn nodeset(&mut self, kind: NodesetKind, args: impl IntoIterator<Item = ItemId>) -> ItemId {
        let xml = self.xml.clone();
        let id = self.add(ItemNodesetFunc { kind, xml }, args);
        self.cx.items[id].base.collation.collation = self.cs;
        id
    }

    fn step(&mut self, axis: Axis, name: &[u8]) {
        let context = self.context;
        self.context = Some(self.nodeset(NodesetKind::Axis(axis, name.to_vec()), context));
    }

    fn is_nodeset(&self, id: ItemId) -> bool {
        nodeset_func(self.cx.items, id).is_some()
    }

    /// `nodeset2bool`
    fn bool_of(&mut self, id: ItemId) -> ItemId {
        if self.is_nodeset(id) {
            self.add(XpathFunc::CastBool, [id])
        } else {
            id
        }
    }

    fn text_of(&self, lex: Lex) -> &[u8] {
        &self.text[lex.beg..lex.end]
    }

    /// At most 32 bytes of the expression from a place on
    fn rest(&self, from: usize) -> &[u8] {
        &self.text[from..self.text.len().min(from + 32)]
    }

    fn raise(&mut self, message: &str, from: usize) {
        let text = [message.as_bytes(), b": '", self.rest(from), b"'"].concat();
        self.raised = Some(self.cx.thd.my_message(ER_UNKNOWN_ERROR, text));
    }

    /// What goes wrong inside ends the reading.
    fn must(&mut self, found: Found) -> Found {
        self.error |= found.is_none();
        found
    }

    /// `create_comparator`
    fn compare(&mut self, mut op: Functype, context: usize, a: ItemId, b: ItemId) -> Found {
        let (a_is_nodeset, b_is_nodeset) = (self.is_nodeset(a), self.is_nodeset(b));
        if a_is_nodeset && b_is_nodeset {
            self.raise("XPATH error: comparison of two nodesets is not supported", context);
            return None;
        }
        let (mut left, mut right) = (a, b);
        let text = Shared::default();
        if a_is_nodeset || b_is_nodeset {
            left = self.add(XpathText(text.clone(), self.cs), []);
        }
        if b_is_nodeset {
            right = a;
            op = match op {
                Functype::Ge => Functype::Le,
                Functype::Le => Functype::Ge,
                Functype::Gt => Functype::Lt,
                Functype::Lt => Functype::Gt,
                op => op,
            };
        }
        match self.cx.items.new_comparison(self.cx.thd, op, left, right) {
            Ok(comparison) => self.item = comparison,
            Err(reported) => {
                self.raised = Some(reported);
                return None;
            }
        }
        if a_is_nodeset || b_is_nodeset {
            let nodes = if a_is_nodeset { a } else { b };
            self.item = self.add(XpathFunc::Compare(text, self.xml.clone()), [nodes, self.item]);
        }
        Some(())
    }

    /// `my_xpath_lex_scan`
    fn scan(&mut self, from: usize) -> Lex {
        let text = self.text;
        let count = |from: usize, is: &dyn Fn(u8) -> bool| text[from..].iter().take_while(|c| is(**c)).count();
        let beg = from + count(from, &|c| c == b' ');
        let Some(&first) = text.get(beg) else {
            return Lex {
                term: Term::Eof,
                beg,
                end: beg,
            };
        };
        let mut end = beg;
        // The bytes of the next character, if it may stand in a name.
        let of_name = |at: usize, kinds: u8, signs: &[u8]| {
            let (length, kind) = self.cs.mb_ctype(&text[at..]);
            (length > 0 && (kind & kinds != 0 || signs.contains(&text[at]))).then_some(length as usize)
        };
        while end < text.len()
            && let Some(length) = match end == beg {
                true => of_name(end, MY_CHAR_L | MY_CHAR_U, b"_"),
                false => of_name(end, MY_CHAR_L | MY_CHAR_U | MY_CHAR_NMR, b"_-."),
            }
        {
            end += length;
        }
        if end > beg {
            let name = &text[beg..end];
            let is = |word: &str| name.eq_ignore_ascii_case(word.as_bytes());
            let term = if text.get(end) == Some(&b'(') {
                let nodetypes = ["comment", "text", "processing-instruction", "node"];
                match FUNCTIONS.iter().position(|f| is(f.0)) {
                    Some(func) => {
                        self.func = func;
                        Term::Func
                    }
                    None if nodetypes.into_iter().any(is) => Term::Nodetype,
                    None => Term::Ident,
                }
            } else if text[end..].starts_with(b"::") {
                match AXES.iter().find(|a| is(a.0)) {
                    Some(&(_, axis)) => {
                        self.axis = axis;
                        Term::Axis
                    }
                    None => Term::Ident,
                }
            } else {
                match () {
                    () if is("and") => Term::And,
                    () if is("or") => Term::Or,
                    () if is("div") => Term::Div,
                    () if is("mod") => Term::Mod,
                    () => Term::Ident,
                }
            };
            return Lex { term, beg, end };
        }
        end = beg + 1;
        let term = match first {
            b'!' | b'$' | b'('..=b'/' | b':' | b'<'..=b'>' | b'@' | b'[' | b']' | b'|' => Term::Sign(first),
            b'0'..=b'9' => {
                end += count(end, &|c| c.is_ascii_digit());
                Term::Digits
            }
            b'"' | b'\'' => {
                end += count(end, &|c| c != first) + 1;
                if end > text.len() {
                    end = text.len();
                    Term::Error
                } else {
                    Term::String
                }
            }
            _ => Term::Error,
        };
        Lex { term, beg, end }
    }

    /// `my_xpath_parse_term`
    fn term(&mut self, term: Term) -> Found {
        if self.lasttok.term != term || self.error {
            return None;
        }
        self.prevtok = self.lasttok;
        self.lasttok = self.scan(self.lasttok.end);
        Some(())
    }

    fn sign(&mut self, sign: u8) -> Found {
        self.term(Term::Sign(sign))
    }

    fn location_path(&mut self) -> Found {
        let context = self.context;
        self.context = context.or(Some(self.rootelement));
        let found = self.relative_location_path().or_else(|| self.absolute_location_path());
        self.item = self.context.expect("just set");
        self.context = context;
        found
    }

    fn absolute_location_path(&mut self) -> Found {
        self.sign(b'/')?;
        self.context = Some(self.rootelement);
        if self.sign(b'/').is_some() {
            self.step(Axis::DescendantOrSelf, b"*");
            return self.relative_location_path();
        }
        self.relative_location_path();
        (!self.error).then_some(())
    }

    fn relative_location_path(&mut self) -> Found {
        self.one_step()?;
        while self.sign(b'/').is_some() {
            if self.sign(b'/').is_some() {
                self.step(Axis::DescendantOrSelf, b"*");
            }
            let step = self.one_step();
            self.must(step)?;
        }
        Some(())
    }

    /// `my_xpath_parse_Step`
    fn one_step(&mut self) -> Found {
        self.named_step().or_else(|| {
            // `AbbreviatedStep`
            self.sign(b'.')?;
            if self.sign(b'.').is_some() {
                self.step(Axis::Parent, b"*");
            }
            Some(())
        })
    }

    /// `my_xpath_parse_AxisSpecifier_NodeTest_opt_Predicate_list`
    fn named_step(&mut self) -> Found {
        self.axis_specifier();
        self.node_test()?;
        while self.sign(b'[').is_some() {
            let before = self.context;
            let element = Shared::default();
            self.context = Some(self.nodeset(NodesetKind::ContextCache(element.clone()), []));
            let found = self.or_expr();
            self.must(found)?;
            let found = self.sign(b']');
            self.must(found)?;
            self.item = self.bool_of(self.item);
            let kind = match self.cx.items.is_bool_func(self.item) {
                true => NodesetKind::Predicate(element),
                false => NodesetKind::Elementbyindex(element),
            };
            let args = [before.expect("a step has a context"), self.item];
            self.context = Some(self.nodeset(kind, args));
        }
        Some(())
    }

    fn axis_specifier(&mut self) {
        // The next word may name an axis, too: this one is read first.
        let axis = self.axis;
        let named = self.term(Term::Axis).map(|()| axis);
        if let Some(axis) = named
            && self.sign(b':').is_some()
            && self.sign(b':').is_some()
        {
            self.axis = axis;
            return;
        }
        self.axis = match self.sign(b'@') {
            Some(()) => Axis::Attribute,
            None => Axis::Child,
        };
    }

    fn node_test(&mut self) -> Found {
        let axis = self.axis;
        if self.sign(b'*').is_some() {
            self.step(axis, b"*");
            return Some(());
        }
        if let Some(name) = self.qname() {
            let name = self.text[name].to_vec();
            self.step(axis, &name);
            return Some(());
        }
        self.term(Term::Nodetype)?;
        self.sign(b'(')?;
        self.sign(b')')
    }

    fn ncname(&mut self) -> Found {
        let terms = [Term::Ident, Term::And, Term::Or, Term::Mod, Term::Div];
        terms.into_iter().find_map(|term| self.term(term))
    }

    fn qname(&mut self) -> Option<Range<usize>> {
        self.ncname()?;
        let beg = self.prevtok.beg;
        if self.sign(b':').is_none() {
            return Some(beg..self.prevtok.end);
        }
        self.ncname()?;
        Some(beg..self.prevtok.end)
    }

    fn primary_expr(&mut self) -> Found {
        if self.sign(b'(').is_some() && self.or_expr().is_some() && self.sign(b')').is_some() {
            return Some(());
        }
        if let Some(()) = self.variable_reference() {
            return Some(());
        }
        if self.term(Term::String).is_some() {
            let text = self.text[self.prevtok.beg + 1..self.prevtok.end - 1].to_vec();
            self.item = self.cx.items.add(Item::string(text, self.cs, Derivation::Coercible));
            return Some(());
        }
        self.number().or_else(|| self.function_call())
    }

    fn number(&mut self) -> Found {
        self.term(Term::Digits)?;
        let beg = self.prevtok.beg;
        if self.sign(b'.').is_none() {
            let digits = self.text_of(self.prevtok);
            self.item = self.cx.items.add(Item::int_literal(digits, false));
            return Some(());
        }
        self.term(Term::Digits);
        let text = &self.text[beg..self.prevtok.end];
        let Some(number) = Item::float_literal(text) else {
            let args = ["double".into(), text.into()];
            self.raised = Some(self.cx.thd.my_error(ER_ILLEGAL_VALUE_FOR_TYPE, &args));
            return None;
        };
        self.item = self.cx.items.add(number);
        Some(())
    }

    /// `$@user_variable`, or `$variable` of the stored program that runs
    fn variable_reference(&mut self) -> Found {
        self.sign(b'$')?;
        let dollar = self.prevtok.beg;
        let is_user_variable = self.sign(b'@').is_some();
        self.term(Term::Ident)?;
        let name = self.text_of(self.prevtok).to_vec();
        if is_user_variable {
            self.item = self.add(ItemFuncGetUserVar::new(&name), []);
            return Some(());
        }
        let same =
            |f: &handler::Field| strings::my_charset_utf8mb3_general_ci.strcasecmp(f.field_name.as_bytes(), &name) == 0;
        let frame = SpFrame::of(self.cx.thd);
        let Some(offset) = frame.and_then(|frame| frame.share.fields.iter().rposition(same)) else {
            self.raise("Unknown XPATH variable at", dollar);
            return None;
        };
        let base = ItemBase {
            used_tables: INNER_TABLE_BIT,
            nullable: true,
            ..Default::default()
        };
        let kind = ItemKind::SpLocal {
            name: name[..].into(),
            offset: offset as u32,
        };
        self.item = self.cx.items.add(Item { base, kind });
        Some(())
    }

    fn function_call(&mut self) -> Found {
        // `(` is read after the name, and it makes no function.
        self.term(Term::Func)?;
        let (name, least, most) = FUNCTIONS[self.func];
        self.sign(b'(')?;
        let mut args = Vec::new();
        while args.len() < most {
            if self.or_expr().is_none() {
                if args.len() < least {
                    return None;
                }
                break;
            }
            args.push(self.item);
            if self.sign(b',').is_none() {
                if args.len() < least {
                    return None;
                }
                break;
            }
        }
        self.sign(b')')?;
        self.item = self.create(name, &args)?;
        Some(())
    }

    /// `create_func_…`
    fn create(&mut self, name: &str, args: &[ItemId]) -> Option<ItemId> {
        let first = args.first().copied();
        let of = first.or(self.context);
        let args = args.iter().copied();
        Some(match name {
            "true" | "false" => self.cx.items.add(Item::bool(name == "true")),
            "not" => {
                let arg = self.bool_of(first?);
                self.cx.items.truth_test(arg, BoolTest::Negated)
            }
            "ceiling" => self.add(ItemFuncIntVal::ceiling(), args),
            "floor" => self.add(ItemFuncIntVal::floor(), args),
            "round" => {
                let digits = self.cx.items.add(Item::int(0, false, 1));
                self.add(ItemFuncRound { truncate: false }, args.chain([digits]))
            }
            "boolean" => self.add(XpathFunc::CastBool, args),
            "number" => self.add(XpathNumber(None), [of.unwrap_or(self.rootelement)]),
            "string-length" => self.add(ItemFuncCharLength, [of?]),
            "last" => self.add(XpathFunc::Count, [self.context?]),
            "position" => self.add(XpathFunc::Position, [self.context?]),
            "contains" => {
                let place = self.add(ItemFuncLocate { is_instr: true }, args);
                self.add(XpathFunc::CastBool, [place])
            }
            // Those after the second are left out, as MySQL does.
            "concat" => self.add(ItemFuncConcat, args.take(2)),
            "substring" => self.add(ItemFuncSubstr, args),
            _ if !self.is_nodeset(first?) => return None,
            "count" => self.add(XpathFunc::Count, args),
            _ => self.add(XpathNumber(Some(self.xml.clone())), args),
        })
    }

    fn union_expr(&mut self) -> Found {
        self.path_expr()?;
        while self.sign(b'|').is_some() {
            let before = self.item;
            if !self.is_nodeset(before) {
                return None;
            }
            let found = self.path_expr().filter(|()| self.is_nodeset(self.item));
            self.must(found)?;
            self.item = self.nodeset(NodesetKind::Union, [before, self.item]);
        }
        Some(())
    }

    /// `my_xpath_parse_PathExpr`, `my_xpath_parse_FilterExpr_opt_slashes_RelativeLocationPath`
    fn path_expr(&mut self) -> Found {
        if self.location_path().is_some() {
            return Some(());
        }
        let context = self.context;
        self.primary_expr()?;
        if self.sign(b'/').is_none() {
            return Some(());
        }
        if !self.is_nodeset(self.item) {
            self.lasttok = self.prevtok;
            self.error = true;
            return None;
        }
        self.context = Some(self.item);
        if self.sign(b'/').is_some() {
            self.step(Axis::DescendantOrSelf, b"*");
        }
        let found = self.relative_location_path();
        self.item = self.context.expect("just set");
        self.context = context;
        found
    }

    /// `my_xpath_parse_OrExpr`
    fn or_expr(&mut self) -> Found {
        if let Err(reported) = check_stack_overrun(self.cx.thd) {
            self.raised = Some(reported);
            return None;
        }
        self.and_expr()?;
        while self.term(Term::Or).is_some() {
            let before = self.item;
            self.and_expr()?;
            self.item = self.cond(false, before);
        }
        Some(())
    }

    fn cond(&mut self, is_and: bool, before: ItemId) -> ItemId {
        let list = vec![self.bool_of(before), self.bool_of(self.item)];
        self.cx.items.new_cond(is_and, list)
    }

    fn and_expr(&mut self) -> Found {
        self.equality_expr()?;
        while self.term(Term::And).is_some() {
            let before = self.item;
            let found = self.equality_expr();
            self.must(found)?;
            self.item = self.cond(true, before);
        }
        Some(())
    }

    fn equality_operator(&mut self) -> Option<Functype> {
        let prevtok = self.prevtok;
        if self.sign(b'!').is_some() {
            if self.sign(b'=').is_some() {
                return Some(Functype::Ne);
            }
            (self.lasttok, self.prevtok) = (self.prevtok, prevtok);
        }
        self.sign(b'=').map(|()| Functype::Eq)
    }

    fn equality_expr(&mut self) -> Found {
        self.comparisons(Self::relational_expr, Self::equality_operator)
    }

    fn relational_operator(&mut self) -> Option<Functype> {
        for (sign, strict, other) in [(b'<', Functype::Lt, Functype::Le), (b'>', Functype::Gt, Functype::Ge)] {
            if self.sign(sign).is_some() {
                return Some(self.sign(b'=').map_or(strict, |()| other));
            }
        }
        None
    }

    fn relational_expr(&mut self) -> Found {
        self.comparisons(Self::additive_expr, Self::relational_operator)
    }

    fn comparisons(&mut self, operand: fn(&mut Self) -> Found, operator: fn(&mut Self) -> Option<Functype>) -> Found {
        operand(self)?;
        let mut context = self.lasttok.beg;
        while let Some(op) = operator(self) {
            let before = self.item;
            let found = operand(self);
            self.must(found)?;
            self.compare(op, context, before, self.item)?;
            context = self.lasttok.beg;
        }
        Some(())
    }

    fn additive_expr(&mut self) -> Found {
        self.multiplicative_expr()?;
        loop {
            let is_plus = self.sign(b'+').is_some();
            if !is_plus && self.sign(b'-').is_none() {
                return Some(());
            }
            let before = self.item;
            let found = self.multiplicative_expr();
            self.must(found)?;
            let args = [before, self.item];
            self.item = match is_plus {
                true => self.add(ItemFuncPlus, args),
                false => self.add(ItemFuncMinus, args),
            };
        }
    }

    fn multiplicative_expr(&mut self) -> Found {
        self.unary_expr()?;
        while let Some(term) = [Term::Sign(b'*'), Term::Div, Term::Mod]
            .into_iter()
            .find(|term| self.term(*term).is_some())
        {
            let before = self.item;
            let found = self.unary_expr();
            self.must(found)?;
            let args = [before, self.item];
            self.item = match term {
                Term::Div => self.add(ItemFuncDivInt::default(), args),
                Term::Mod => self.add(ItemFuncMod, args),
                _ => self.add(ItemFuncMul, args),
            };
        }
        Some(())
    }

    fn unary_expr(&mut self) -> Found {
        if self.sign(b'-').is_none() {
            return self.union_expr();
        }
        if let Err(reported) = check_stack_overrun(self.cx.thd) {
            self.raised = Some(reported);
            return None;
        }
        self.unary_expr()?;
        self.item = self.add(ItemFuncNeg, [self.item]);
        Some(())
    }
}

fn check_stack_overrun(thd: &mut Thd) -> Result<(), Reported> {
    /// `STACK_MIN_SIZE`, and what resolving and evaluating as deep an expression needs.
    const NEEDED: usize = 8 * 20 * 1024;
    let Some(used) = session::stack_overrun(NEEDED) else {
        return Ok(());
    };
    let size = session::GLOBAL.thread_stack.get();
    let args = [(used as u64).into(), size.into(), (NEEDED as u64).into()];
    Err(thd.my_error(ER_STACK_OVERRUN_NEED_MORE, &args))
}

/// An expression has no names of columns and no subqueries.
struct NoNames;

impl NameResolver for NoNames {
    fn resolve_field(
        &mut self,
        _: &mut Thd,
        _: &mut Items,
        _: &mut OpenTables,
        _: &mut ItemId,
    ) -> Result<(), Reported> {
        unreachable!("XPath has no columns")
    }
    fn resolve_ref(&mut self, _: &mut Thd, _: &mut Items, _: &mut OpenTables, _: &mut ItemId) -> Result<(), Reported> {
        unreachable!("XPath has no references")
    }
    fn resolve_subquery(
        &mut self,
        _: &mut Thd,
        _: &mut Items,
        _: &mut OpenTables,
        _: &mut ItemId,
    ) -> Result<(), Reported> {
        unreachable!("XPath has no subqueries")
    }
    fn check_grouping(&self, _: &mut Thd, _: usize) -> Result<TableMap, Reported> {
        unreachable!("XPath has no GROUPING()")
    }
    fn init_sum_func_check(&mut self, _: &mut Thd, _: &mut Items, _: ItemId) -> Result<(), Reported> {
        unreachable!("XPath has no aggregates")
    }
    fn check_sum_func(&mut self, _: &mut Thd, _: &mut Items, _: &mut ItemId) -> Result<(), Reported> {
        unreachable!("XPath has no aggregates")
    }
}

/// `nodeset_func` with the items it is made of.
struct Query {
    items: Items,
    root: ItemId,
    xml: Shared<Arc<Document>>,
}

impl Query {
    /// `parse_xpath`, of an expression that is not NULL.
    fn parse(thd: &mut Thd, tables: &mut OpenTables, text: &[u8], cs: &'static CharsetInfo) -> Result<Query, Reported> {
        let (mut items, xml) = (Items::default(), Shared::<Arc<Document>>::default());
        let mut cx = ResolveContext {
            thd,
            items: &mut items,
            tables,
            names: &mut NoNames,
            view_context_analysis: false,
            in_ands: false,
        };
        let kind = NodesetKind::Rootelement;
        let rootelement = ItemNodesetFunc { kind, xml: xml.clone() };
        let rootelement = cx.items.add(Item::func(Box::new(rootelement), []));
        cx.items[rootelement].base.collation.collation = cs;
        let begin = Lex {
            term: Term::Error,
            beg: 0,
            end: 0,
        };
        let mut xpath = Xpath {
            cx: &mut cx,
            text,
            cs,
            xml: xml.clone(),
            lasttok: begin,
            prevtok: begin,
            axis: Axis::Ancestor,
            func: 0,
            item: rootelement,
            context: None,
            rootelement,
            error: false,
            raised: None,
        };
        xpath.lasttok = xpath.scan(0);
        if xpath.or_expr().is_none() || xpath.term(Term::Eof).is_none() {
            let rest = xpath.rest(xpath.lasttok.beg);
            let message = [b"XPATH syntax error: '", rest, b"'"].concat();
            return Err(thd.my_message(ER_UNKNOWN_ERROR, message));
        }
        if let Some(reported) = xpath.raised.take() {
            return Err(reported);
        }
        let mut root = xpath.item;
        cx.fix_fields(&mut root)?;
        Ok(Query { items, root, xml })
    }
}

/// `Item_func_xml_extractvalue`, and with `update` `Item_func_xml_update`
pub struct ItemXmlStrFunc {
    pub update: bool,
    query: RefCell<Option<Query>>,
    /// `nodeset_func_permanent`: the expression is a literal.
    permanent: bool,
}

impl ItemXmlStrFunc {
    pub fn new(update: bool) -> ItemXmlStrFunc {
        ItemXmlStrFunc {
            update,
            query: RefCell::default(),
            permanent: false,
        }
    }
}

/// A copy reads its expression itself.
impl Clone for ItemXmlStrFunc {
    fn clone(&self) -> ItemXmlStrFunc {
        ItemXmlStrFunc::new(self.update)
    }
}

/// `parse_xml`; what is wrong with the text is a warning.
fn parse_xml(thd: &mut Thd, text: &[u8]) -> Option<Document> {
    match Document::parse(text.to_vec()) {
        Ok(document) => Some(document),
        Err(message) => {
            let args = ["XML".into(), (&message[..]).into()];
            thd.push_warning(Severity::Warning, ER_WRONG_VALUE, &args);
            None
        }
    }
}

impl FuncImpl for ItemXmlStrFunc {
    fn func_name(&self) -> &'static str {
        if self.update { "updatexml" } else { "extractvalue" }
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        cx.reject_vector(self.func_name(), args)?;
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.collation = cx.agg_for_comparison(self.func_name(), args)?;
        me.set_data_type_string_32(MAX_BLOB_WIDTH);
        let cs = me.collation.collation;
        if cs.mbminlen > 1 {
            let message = format!("Character set '{}' is not supported by XPATH", cs.csname);
            return Err(cx.thd.my_message(ER_UNKNOWN_ERROR, message.into_bytes()));
        }
        let query = &cx.items[args[1]].base;
        if !query.const_for_execution() {
            let message = b"Only constant XPATH queries are supported".to_vec();
            return Err(cx.thd.my_message(ER_UNKNOWN_ERROR, message));
        }
        let may_evaluate = cx.may_evaluate_const(args[1]) || cx.items[args[1]].basic_const_item();
        if query.const_item() && may_evaluate {
            let mut text = Buf::new();
            let found = cx.eval_const(&[args[1]], |cx| cx.val_str(args[1], &mut text))?;
            cx.thd.check_error()?;
            if found.is_some() {
                let query = Query::parse(cx.thd, cx.tables, text.as_bytes(), cs)?;
                *self.query.get_mut() = Some(query);
                self.permanent = true;
            }
        }
        Ok(())
    }
    fn cleanup(&self) {
        if !self.permanent {
            self.query.take();
        }
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        if self.query.borrow().is_none() {
            let mut text = Buf::new();
            if cx.val_str(args[1], &mut text)?.is_none() {
                cx.thd.check_error()?;
                return Ok(None);
            }
            let query = Query::parse(cx.thd, cx.tables, text.as_bytes(), cs)?;
            self.query.replace(Some(query));
        }
        let query = self.query.borrow();
        let query = query.as_ref().expect("just made");
        let (mut text, mut replacement) = (Buf::new(), Buf::new());
        if self.update {
            if cx.eval_string_arg(cs, args[0], &mut text)?.is_none()
                || cx.eval_string_arg(cs, args[2], &mut replacement)?.is_none()
            {
                return Ok(None);
            }
        } else if cx.val_str(args[0], &mut text)?.is_none() {
            return Ok(None);
        }
        let Some(document) = parse_xml(cx.thd, text.as_bytes()) else {
            return Ok(None);
        };
        let document = Arc::new(document);
        query.xml.set(document.clone());
        let mut inner = EvalContext {
            thd: &mut *cx.thd,
            items: &query.items,
            tables: &mut *cx.tables,
            services: cx.services,
        };
        if !self.update {
            return inner.val_str(query.root, out);
        }
        if nodeset_func(&query.items, query.root).is_none() {
            return Ok(None);
        }
        let nodes = val_nodeset(&mut inner, query.root)?;
        let &[Filter { num, .. }] = &nodes[..] else {
            out.copy_from(text.as_bytes(), cs);
            return Ok(Some(()));
        };
        let node: &Node = &document.nodes[num];
        if node.level == 0 {
            out.copy_from(replacement.as_bytes(), cs);
            return Ok(Some(()));
        }
        // The brackets of a tag go with it.
        let offs = usize::from(node.kind == NodeType::Tag);
        out.copy_from(&text.as_bytes()[..node.text.start - offs], cs);
        out.as_mut_vec().extend_from_slice(replacement.as_bytes());
        let rest = text.as_bytes().get(node.tagend + offs..).unwrap_or_default();
        out.as_mut_vec().extend_from_slice(rest);
        Ok(Some(()))
    }
}
