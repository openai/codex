use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

type ErasedData = Arc<dyn Any + Send + Sync>;

/// Typed values supplied before an [`ExtensionData`] scope is created.
///
/// Hosts may retain a clone when later operations must use the same initial
/// inputs. Cloning freezes the attachment map and shares each value by `Arc`;
/// values with interior mutability remain shared. This type does not install
/// extensions or provide persistence.
#[derive(Clone, Debug, Default)]
pub struct ExtensionDataInit {
    entries: HashMap<TypeId, ErasedData>,
}

impl ExtensionDataInit {
    /// Creates an empty extension data initializer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores `value` as the initial attachment of type `T`.
    pub fn insert<T>(&mut self, value: T) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        self.entries
            .insert(TypeId::of::<T>(), Arc::new(value))
            .map(downcast_data)
    }

    /// Consumes a startup-only attachment before creating the live scope.
    pub fn remove<T: Any + Send + Sync>(&mut self) -> Option<Arc<T>> {
        self.entries.remove(&TypeId::of::<T>()).map(downcast_data)
    }

    /// Returns a host-supplied initial attachment without creating a mutable scope.
    pub fn get<T>(&self) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        let value = self.entries.get(&TypeId::of::<T>())?.clone();
        Some(downcast_data(value))
    }
}

/// Typed extension-owned data attached to one host object.
#[derive(Debug)]
pub struct ExtensionData {
    level_id: String,
    entries: Mutex<HashMap<TypeId, ErasedData>>,
}

impl ExtensionData {
    /// Creates an empty attachment map for one host-owned scope.
    pub fn new(level_id: impl Into<String>) -> Self {
        Self::new_with_init(level_id, ExtensionDataInit::default())
    }

    /// Creates an attachment map seeded with host-supplied initial data.
    pub fn new_with_init(level_id: impl Into<String>, init: ExtensionDataInit) -> Self {
        Self {
            level_id: level_id.into(),
            entries: Mutex::new(init.entries),
        }
    }

    /// Returns the host identity for the scope this data is attached to.
    pub fn level_id(&self) -> &str {
        &self.level_id
    }

    /// Returns the attached value of type `T`, if one exists.
    pub fn get<T>(&self) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        let value = self.entries().get(&TypeId::of::<T>())?.clone();
        Some(downcast_data(value))
    }

    /// Returns the attached value of type `T`, inserting one from `init` when absent.
    ///
    /// The initializer runs while this map is locked, so it should stay cheap;
    /// heavyweight lazy work belongs inside the attached value itself.
    pub fn get_or_init<T>(&self, init: impl FnOnce() -> T) -> Arc<T>
    where
        T: Any + Send + Sync,
    {
        let mut entries = self.entries();
        let value = entries
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(init()));
        downcast_data(Arc::clone(value))
    }

    /// Stores `value` as the attachment of type `T`, returning any previous value.
    pub fn insert<T>(&self, value: T) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        self.insert_arc(Arc::new(value))
    }

    /// Stores a shared attachment without cloning its contents.
    pub fn insert_arc<T>(&self, value: Arc<T>) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        self.entries()
            .insert(TypeId::of::<T>(), value)
            .map(downcast_data)
    }

    /// Stores `value` only when `should_insert` accepts the current attachment.
    ///
    /// The predicate and insertion happen while this map is locked, so concurrent
    /// callers cannot replace a value after checking a stale attachment.
    pub fn insert_if<T>(&self, value: T, should_insert: impl FnOnce(Option<&T>) -> bool) -> bool
    where
        T: Any + Send + Sync,
    {
        let mut entries = self.entries();
        let existing = entries
            .get(&TypeId::of::<T>())
            .map(|value| downcast_data::<T>(Arc::clone(value)));
        if !should_insert(existing.as_deref()) {
            return false;
        }
        entries.insert(TypeId::of::<T>(), Arc::new(value));
        true
    }

    /// Returns whether this exact snapshot is still attached, even if a replacement
    /// could have identical contents.
    pub fn is_current<T: Any + Send + Sync>(&self, snapshot: &Arc<T>) -> bool {
        self.get::<T>()
            .is_some_and(|current| Arc::ptr_eq(&current, snapshot))
    }

    /// Updates an attachment only while the exact snapshot that produced it is still current.
    /// Check and write under one lock so a concurrent replacement cannot slip between them.
    pub fn set_if_current<K: Any + Send + Sync, T: Any + Send + Sync>(
        &self,
        snapshot: &Arc<K>,
        value: Option<T>,
    ) {
        let mut entries = self.entries();
        if !entries
            .get(&TypeId::of::<K>())
            .is_some_and(|current| Arc::ptr_eq(snapshot, &downcast_data(Arc::clone(current))))
        {
            return;
        }
        if let Some(value) = value {
            entries.insert(TypeId::of::<T>(), Arc::new(value));
        } else {
            entries.remove(&TypeId::of::<T>());
        }
    }

    /// Removes and returns the attached value of type `T`, if one exists.
    pub fn remove<T>(&self) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        self.entries().remove(&TypeId::of::<T>()).map(downcast_data)
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<TypeId, ErasedData>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn downcast_data<T>(value: ErasedData) -> Arc<T>
where
    T: Any + Send + Sync,
{
    let Ok(value) = value.downcast::<T>() else {
        unreachable!("typed extension data stored an incompatible value");
    };
    value
}
