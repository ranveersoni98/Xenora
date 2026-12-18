use xenora_fastmem::{FastMem, PAGE_SIZE, Regions, Translation};
use xenora_loader::{MemoryError as Error, MemoryPermissions as Perm};

#[derive(Clone, Copy)]
pub struct Mapping {
    pub base: u64,
    pub size: usize,
    pub permissions: Perm,
}

#[derive(Default)]
pub struct Layout(pub Vec<Mapping>);

impl Regions for Layout {
    fn exact(&self, a: u64) -> Option<Translation> {
        let index = self.0.partition_point(|m| m.base <= a).checked_sub(1)?;
        let offset = a - self.0[index].base;
        (offset < self.0[index].size as u64).then_some(Translation { index, offset })
    }
    fn base(&self, i: usize) -> u64 {
        self.0[i].base
    }
    fn covers_page(&self, i: usize, page: u64) -> bool {
        let m = self.0[i];
        m.base <= page && page + PAGE_SIZE <= m.base + m.size as u64
    }
}

// Independent dense backing for the checked eight-byte operations under test.
pub struct Model {
    pub cache: FastMem<Layout>,
    pub bytes: Vec<Vec<u8>>,
}

impl Model {
    pub fn new() -> Self {
        Self {
            cache: FastMem::new(Layout::default()),
            bytes: vec![],
        }
    }
    pub fn insert(&mut self, m: Mapping, data: Vec<u8>) {
        assert_eq!(data.len(), m.size);
        let regions = &mut self.cache.edit().0;
        let i = regions.partition_point(|r| r.base < m.base);
        regions.insert(i, m);
        self.bytes.insert(i, data);
    }

    // Validate all bytes before committing even the first one.
    fn locations(&self, a: u64, write: bool) -> Result<[Translation; 8], Error> {
        a.checked_add(8).ok_or(Error::Overflow)?;
        let mut locations = [Translation {
            index: 0,
            offset: 0,
        }; 8];
        for (step, location) in locations.iter_mut().enumerate() {
            let address = a + step as u64;
            *location = self
                .cache
                .resolve(address)
                .ok_or(Error::UnmappedAddress(address))?;
            let p = self.cache.regions().0[location.index].permissions;
            if !(if write { p.write } else { p.read }) {
                return Err(Error::PermissionViolation {
                    address,
                    required: if write { "write" } else { "read" },
                });
            }
        }
        Ok(locations)
    }
    pub fn read(&self, a: u64) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(
            self.locations(a, false)?
                .map(|t| self.bytes[t.index][t.offset as usize]),
        ))
    }
    pub fn write(&mut self, a: u64, v: u64) -> Result<(), Error> {
        for (t, b) in self.locations(a, true)?.into_iter().zip(v.to_le_bytes()) {
            self.bytes[t.index][t.offset as usize] = b;
        }
        Ok(())
    }
}
