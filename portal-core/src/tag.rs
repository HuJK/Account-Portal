//! Tags (DESIGN §11.2): words put on things that the team's request rules can ask about. One
//! mechanism for whatever carries them: a thing keeps a set of tag names, and the tags there may
//! be are listed here, each with what it goes on, who puts it there and what it means. A new tag
//! is one more entry; the rules, the API and the pages take it from this list.

use std::collections::BTreeSet;

use crate::error::{invalid, Result};

/// What a tag goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagOn {
    /// A GPU plan (and a change of one, which carries the whole plan).
    Plan,
    Gpu,
}

impl TagOn {
    pub fn as_str(self) -> &'static str {
        match self {
            TagOn::Plan => "plan",
            TagOn::Gpu => "gpu",
        }
    }
}

/// Who may put a tag on or take it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetBy {
    /// Whoever may edit the thing: for a plan, its holder's managers.
    Holder,
    /// Those who look after it: for a plan whoever approves, for a GPU whoever may change it.
    Admin,
}

impl SetBy {
    pub fn as_str(self) -> &'static str {
        match self {
            SetBy::Holder => "holder",
            SetBy::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TagDef {
    pub name: &'static str,
    pub on: TagOn,
    pub set_by: SetBy,
    /// A short label for pages, per language.
    pub label: (&'static str, &'static str),
    /// What it means, per language.
    pub about: (&'static str, &'static str),
}

/// The tags the request rules count by (crate::gpu_rules).
pub const SHAREABLE: &str = "shareable";
pub const REQUIRE_REVIEW: &str = "require-review";

/// Every tag there may be.
pub const TAGS: &[TagDef] = &[
    TagDef {
        name: SHAREABLE,
        on: TagOn::Plan,
        set_by: SetBy::Holder,
        label: ("可共用", "shareable"),
        about: (
            "別人申請和這個計畫同時段、同一張 GPU 時，「和不可共用的計畫重疊」這一項不算它：可以送審，而不是直接拒絕。只在申請時看；審核的人直接分配不受影響。",
            "When others ask for the same GPUs at the same time, \"overlaps a plan that does not share\" leaves it out: they may go to review rather than be turned down. Only looked at when somebody asks; whoever approves allocates regardless.",
        ),
    },
    TagDef {
        name: REQUIRE_REVIEW,
        on: TagOn::Gpu,
        set_by: SetBy::Admin,
        label: ("需審核", "review required"),
        about: (
            "申請這張 GPU 時，「不含需審核的 GPU」這一項不成立：不會自動核准，一定要有人審核。只在申請時看。",
            "Asking for this GPU, \"no GPU that requires review\" does not hold: it never goes through on its own. Only looked at when somebody asks.",
        ),
    },
];

/// The tag of that name that goes on `on`.
pub fn def(on: TagOn, name: &str) -> Option<&'static TagDef> {
    TAGS.iter().find(|t| t.on == on && t.name == name)
}

/// The tags one thing carries, by name, sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags(BTreeSet<String>);

impl Tags {
    /// Tags as somebody gives them for a thing of `on`: each one has to be there for it.
    pub fn new<S: AsRef<str>>(on: TagOn, names: &[S]) -> Result<Tags> {
        let mut out = BTreeSet::new();
        for n in names {
            let n = n.as_ref().trim();
            if def(on, n).is_none() {
                return invalid(format!("there is no tag {n:?} for a {}", on.as_str()));
            }
            out.insert(n.to_string());
        }
        Ok(Tags(out))
    }

    /// As the database keeps them: a JSON array. Kept as they are, even a tag no longer listed.
    pub fn from_json(s: &str) -> Option<Tags> {
        serde_json::from_str::<BTreeSet<String>>(s).ok().map(Tags)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.0).unwrap_or_else(|_| "[]".into())
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// The tags in one of the two and not the other.
    pub fn changed<'a>(&'a self, other: &'a Tags) -> impl Iterator<Item = &'a str> {
        self.0.symmetric_difference(&other.0).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_tags_for_their_things() {
        let t = Tags::new(TagOn::Plan, &["shareable", " shareable "]).unwrap();
        assert_eq!(t.names().collect::<Vec<_>>(), ["shareable"]);
        assert!(Tags::new(TagOn::Gpu, &["shareable"]).is_err());
        assert!(Tags::new(TagOn::Plan, &["sharable"]).is_err());
        assert!(Tags::new(TagOn::Gpu, &["require-review"])
            .unwrap()
            .has("require-review"));
        assert_eq!(Tags::from_json(&t.to_json()), Some(t));
        assert_eq!(Tags::from_json("[]"), Some(Tags::default()));
    }
}
