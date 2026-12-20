use super::SpaceQuery;
use core_foundation::{
    array::CFArray,
    base::{CFGetTypeID, CFType, TCFType},
    number::CFNumber,
};

#[derive(Debug)]
pub(crate) struct MembershipUnavailable;

impl SpaceQuery {
    pub(crate) fn can_read_membership(&self) -> bool {
        self.copy_spaces_for_windows.is_some()
    }

    pub(crate) fn lookup_window_spaces(
        &self,
        window_id: u32,
    ) -> Result<Option<Vec<u64>>, MembershipUnavailable> {
        let copy_spaces = self.copy_spaces_for_windows.ok_or(MembershipUnavailable)?;
        let window_number = CFNumber::from(i64::from(window_id));
        let windows = CFArray::from_copyable(&[window_number.as_CFTypeRef()]);
        let result_ptr = unsafe { copy_spaces(self.connection_id, 0x7, windows.as_CFTypeRef()) };
        if result_ptr.is_null() {
            return Err(MembershipUnavailable);
        }
        let result = unsafe { CFType::wrap_under_create_rule(result_ptr) }
            .downcast_into::<CFArray>()
            .ok_or(MembershipUnavailable)?;
        let mut space_ids = Vec::with_capacity(result.len() as usize);
        for item in result.iter() {
            let item = *item;
            if item.is_null() || unsafe { CFGetTypeID(item) } != CFNumber::type_id() {
                return Err(MembershipUnavailable);
            }
            let number = unsafe { CFNumber::wrap_under_get_rule(item.cast()) };
            let space_id = number
                .to_i64()
                .and_then(|value| u64::try_from(value).ok())
                .ok_or(MembershipUnavailable)?;
            if space_id != 0 {
                space_ids.push(space_id);
            }
        }
        Ok((!space_ids.is_empty()).then_some(space_ids))
    }

    pub(crate) fn window_space_ids(&self, window_id: u32) -> Option<Vec<u64>> {
        self.lookup_window_spaces(window_id).ok().flatten()
    }
}
