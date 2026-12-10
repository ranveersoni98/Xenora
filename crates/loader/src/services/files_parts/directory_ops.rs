// The operations the wide and narrow forms share. Each answers the error
// code it fails with, and the closures translate it through `fail`.

fn create_directory(objects: &mut super::ObjectState, path: &str) -> Result<(), u32> {
    let parent = parent(path);
    if !parent.is_empty() && !objects.directories.contains(parent) {
        return Err(PATH_NOT_FOUND);
    }
    if objects.directories.contains(path)
        || objects.files.contains_key(path)
        || objects.hardlinks.contains_key(path)
        || objects.symlinks.contains_key(path)
    {
        return Err(ALREADY_EXISTS);
    }
    if objects.directories.len() >= MAX_DIRECTORIES {
        return Err(DISK_FULL);
    }
    objects.directories.insert(path.to_owned());
    Ok(())
}

fn remove_directory(objects: &mut super::ObjectState, path: &str) -> Result<(), u32> {
    if !objects.directories.contains(path) {
        return Err(PATH_NOT_FOUND);
    }
    if objects.directories.iter().any(|key| parent(key) == path)
        || objects.files.keys().any(|key| parent(key) == path)
        || objects.hardlinks.keys().any(|key| parent(key) == path)
        || objects.symlinks.keys().any(|key| parent(key) == path)
    {
        return Err(DIRECTORY_NOT_EMPTY);
    }
    objects.directories.remove(path);
    Ok(())
}

fn move_file(
    objects: &mut super::ObjectState,
    source: &str,
    target: &str,
    replace_existing: bool,
) -> Result<(), u32> {
    if [source, target].into_iter().any(|name| objects.cxiii_streams.contains_key(
        objects.hardlinks.get(name).map_or(name, String::as_str))) {
        return Err(ERROR_ACCESS_DENIED);
    }
    if [parent(source), parent(target)]
        .into_iter()
        .any(|path| !path.is_empty() && !objects.directories.contains(path))
    {
        return Err(PATH_NOT_FOUND);
    }
    if objects.directories.contains(source) {
        return Err(ERROR_NOT_SUPPORTED);
    }
    if !objects.files.contains_key(source) && !objects.hardlinks.contains_key(source) {
        return Err(FILE_NOT_FOUND);
    }
    // A failed move must not modify the destination: every validation,
    // including the open-source sharing check, runs before a replaceable
    // target is removed. `MOVEFILE_REPLACE_EXISTING` only permits the
    // removal; it does not make the removal happen first.
    if objects
        .handles
        .values()
        .any(|object| matches!(object, GuestObject::File(file) if file.path == source))
    {
        return Err(SHARING_VIOLATION);
    }
    let target_is_directory = objects.directories.contains(target);
    let target_exists = objects.files.contains_key(target)
        || target_is_directory
        || objects.hardlinks.contains_key(target);
    if target_exists {
        if !replace_existing || source == target {
            return Err(ALREADY_EXISTS);
        }
        if target_is_directory {
            return Err(ERROR_ACCESS_DENIED);
        }
        if objects
            .handles
            .values()
            .any(|object| matches!(object, GuestObject::File(file) if file.path == target))
        {
            return Err(SHARING_VIOLATION);
        }
        objects.drive_remove(target);
    }
    objects.drive_rename(source, target);
    Ok(())
}

/// Copies a file inside the drive: `CopyFile` of either width. Windows
/// refuses a copy onto itself with a sharing violation, and the copy of an
/// open file shares the content the opener sees.
fn copy_file(
    objects: &mut super::ObjectState,
    source: &str,
    target: &str,
    fail_if_exists: bool,
) -> Result<(), u32> {
    if source == target {
        return Err(SHARING_VIOLATION);
    }
    if [parent(source), parent(target)]
        .into_iter()
        .any(|path| !path.is_empty() && !objects.directories.contains(path))
    {
        return Err(PATH_NOT_FOUND);
    }
    if objects.directories.contains(source) || objects.directories.contains(target) {
        return Err(ERROR_ACCESS_DENIED);
    }
    let canonical = objects.hardlinks.get(source).map_or(source, String::as_str);
    let target_canonical = objects.hardlinks.get(target).map_or(target, String::as_str);
    if objects.cxiii_streams.contains_key(canonical) || objects.cxiii_streams.contains_key(target_canonical) {
        return Err(ERROR_NOT_SUPPORTED);
    }
    let Some(data) = objects.files.get(canonical).cloned() else {
        return Err(FILE_NOT_FOUND);
    };
    if fail_if_exists
        && (objects.files.contains_key(target) || objects.hardlinks.contains_key(target))
    {
        return Err(FILE_EXISTS);
    }
    let copied = data.lock().expect("synthetic file").clone();
    objects
        .files
        .insert(target.to_owned(), Arc::new(Mutex::new(copied)));
    Ok(())
}
