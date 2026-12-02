/// Observe files without letting an adapter launch a command in the identity scope.
pub(crate) fn inspect<T>(host: &dyn layr_adapter::Host, mut read: impl FnMut() -> T) -> Option<T> {
    let mut result = None;
    host.read_filesystem(&mut || result = Some(read())).ok()?;
    result
}
