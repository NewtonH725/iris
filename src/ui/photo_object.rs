use std::cell::{Cell, RefCell};

use gtk4::glib::Properties;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{gdk, glib};

use crate::core::types::{
    AssetKind, CullingMetadata, PhotoAsset, PickFlag, TargetAssetStatus, TargetFileRef,
    TargetSyncState,
};

mod imp {
    use super::*;

    #[derive(Default, Properties)]
    #[properties(wrapper_type = super::PhotoObject)]
    pub struct PhotoObject {
        #[property(get, set)]
        asset_id: Cell<u64>,
        #[property(get, set)]
        stem: RefCell<String>,
        #[property(get, set)]
        kind_label: RefCell<String>,
        #[property(get, set)]
        rating: Cell<u8>,
        #[property(get, set)]
        pick_flag: Cell<u8>,
        #[property(get, set)]
        target_sync_state: Cell<u8>,
        #[property(get, set)]
        thumbnail: RefCell<Option<gdk::Texture>>,

        pub(super) asset: RefCell<Option<PhotoAsset>>,
        pub(super) target_refs: RefCell<Vec<TargetFileRef>>,
        pub(super) target_error: RefCell<Option<String>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PhotoObject {
        const NAME: &'static str = "IrisPhotoObject";
        type Type = super::PhotoObject;
    }

    #[glib::derived_properties]
    impl ObjectImpl for PhotoObject {}
}

glib::wrapper! {
    pub struct PhotoObject(ObjectSubclass<imp::PhotoObject>);
}

impl PhotoObject {
    pub fn from_asset(asset: &PhotoAsset) -> Self {
        let kind_str = match asset.kind {
            AssetKind::RawPlusJpg => "RAW+JPG",
            AssetKind::RawOnly => "RAW",
            AssetKind::JpgOnly => "JPG",
        };
        let obj: Self = glib::Object::builder()
            .property("asset-id", asset.id as u64)
            .property("stem", &asset.stem)
            .property("kind-label", kind_str)
            .property("rating", asset.culling.rating)
            .property("pick-flag", asset.culling.pick.as_digikam_label())
            .build();
        *obj.imp().asset.borrow_mut() = Some(asset.clone());
        obj
    }

    pub fn asset(&self) -> Option<PhotoAsset> {
        self.imp().asset.borrow().clone()
    }

    pub fn set_asset(&self, asset: PhotoAsset) {
        self.set_rating(asset.culling.rating);
        self.set_pick_flag(asset.culling.pick.as_digikam_label());
        *self.imp().asset.borrow_mut() = Some(asset);
    }

    pub fn update_culling(&self, meta: CullingMetadata, xmp_path: Option<std::path::PathBuf>) {
        self.set_rating(meta.rating);
        self.set_pick_flag(meta.pick.as_digikam_label());
        if let Some(ref mut a) = *self.imp().asset.borrow_mut() {
            a.culling = meta;
            if let Some(p) = xmp_path {
                a.xmp_path = Some(p);
            }
        }
    }

    pub fn culling(&self) -> CullingMetadata {
        CullingMetadata {
            rating: self.rating(),
            pick: PickFlag::from_u8(self.pick_flag()),
        }
    }

    pub fn target_status(&self) -> TargetAssetStatus {
        TargetAssetStatus {
            state: TargetSyncState::from_u8(self.target_sync_state()),
            target_refs: self.imp().target_refs.borrow().clone(),
            error_message: self.imp().target_error.borrow().clone(),
        }
    }

    pub fn set_target_status(&self, status: TargetAssetStatus) {
        *self.imp().target_refs.borrow_mut() = status.target_refs;
        *self.imp().target_error.borrow_mut() = status.error_message;
        self.set_target_sync_state(status.state.as_u8());
    }
}
