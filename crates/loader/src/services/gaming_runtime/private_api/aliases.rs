fn alias_arity(name: &str) -> Option<u8> {
    ALIAS_ARITY
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, arity)| *arity)
}

fn user_alias_arity(name: &str) -> Option<u8> {
    USER_ALIASES
        .iter()
        .chain(USER_OPTIONAL_ALIASES.iter())
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, arity)| *arity)
}

