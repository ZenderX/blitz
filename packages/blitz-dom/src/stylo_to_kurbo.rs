use euclid::default::{Rect, Transform3D};
use kurbo::{Affine, Vec2};
use style::{
    properties::generated::style_structs::Box as BoxStyleStruct,
    values::{
        computed::{CSSPixelLength, Rotate},
        generics::transform::{Scale, Translate, get_normalized_vector_and_angle},
    },
};

// 6. Current Transformation Matrix
//
// The transformation matrix is computed from the transform, transform-origin, translate, rotate, scale, and offset properties as follows:
//
//   - Start with the identity matrix.
//   - Translate by the computed X, Y, and Z values of transform-origin.
//   - Translate by the computed X, Y, and Z values of translate.
//   - Rotate by the computed <angle> about the specified axis of rotate.
//   - Scale by the computed X, Y, and Z values of scale.
//   - Translate and rotate by the transform specified by offset.
//   - Multiply by each of the transform functions in transform from left to right.
//   - Translate by the negated computed X, Y and Z values of transform-origin.
//
// <https://drafts.csswg.org/css-transforms-2/#ctm>
pub fn resolve_2d_transform(
    box_styles: &BoxStyleStruct,
    reference_box: Rect<CSSPixelLength>,
) -> Option<Affine> {
    let translate = match &box_styles.translate {
        Translate::None => None,
        Translate::Translate(x, y, z) => Some(Transform3D::translation(
            x.resolve(reference_box.width()).px() as f64,
            y.resolve(reference_box.height()).px() as f64,
            z.px() as f64,
        )),
    };

    let rotate = match &box_styles.rotate {
        Rotate::None => None,
        Rotate::Rotate(angle) => Some(Transform3D::rotation(
            0.0,
            0.0,
            1.0,
            euclid::Angle::radians(angle.radians64()),
        )),
        Rotate::Rotate3D(x, y, z, angle) => {
            let (x, y, z, angle) = get_normalized_vector_and_angle(*x, *y, *z, angle.radians64());
            Some(Transform3D::rotation(
                x as f64,
                y as f64,
                z as f64,
                euclid::Angle::radians(angle),
            ))
        }
    };

    let scale_transform = match &box_styles.scale {
        Scale::None => None,
        Scale::Scale(x, y, z) => Some(Transform3D::scale(*x as f64, *y as f64, *z as f64)),
    };

    let transform = if box_styles.transform.0.is_empty() {
        None
    } else {
        box_styles
            .transform
            .to_transform_3d_matrix_f64(Some(&reference_box))
            .ok()
            .map(|(t, _has_3d)| t)
    };

    // TODO: support the "offset" property
    // <https://developer.mozilla.org/en-US/docs/Web/CSS/Reference/Properties/offset>

    // euclid multiplies row vectors, so the first matrix here is the first applied to a point
    let matrix = [transform, scale_transform, rotate, translate]
        .into_iter()
        .flatten()
        .reduce(|applied, next| applied.then(&next))?;

    // Apply the transform origin by:
    //   - Translating by the origin offset
    //   - Applying our transform
    //   - Translating by the inverse of the origin offset
    let transform_origin = &box_styles.transform_origin;
    let origin_translation = Affine::translate(Vec2 {
        x: (reference_box.origin.x + transform_origin.horizontal.resolve(reference_box.width()))
            .px() as f64,
        y: (reference_box.origin.y + transform_origin.vertical.resolve(reference_box.height())).px()
            as f64,
    });

    // The x and y of the origin wrap the 2D fit; its z has to go into the 3D matrix
    let origin_depth = transform_origin.depth.px() as f64;
    let matrix = Transform3D::translation(0.0, 0.0, -origin_depth)
        .then(&matrix)
        .then(&Transform3D::translation(0.0, 0.0, origin_depth));

    let mut resolved = origin_translation * affine_fit(&matrix) * origin_translation.inverse();
    if !resolved.is_finite() {
        resolved = COLLAPSED;
    }

    if resolved != Affine::IDENTITY {
        Some(resolved)
    } else {
        None
    }
}

/// What `scale(0)` resolves to: the box paints nothing and takes no hit.
const COLLAPSED: Affine = Affine::new([0.0; 6]);

/// The affine closest to `matrix`'s projection of the element's plane around the origin:
/// its value and first derivatives there. A 2D matrix comes out unchanged.
///
/// Painting is affine only, so the far edges of a perspective box do not converge.
/// A box whose origin lies on or behind the viewer (`w <= 0`) collapses.
///
/// <https://drafts.csswg.org/css-transforms-2/#3d-transform-rendering>
fn affine_fit(matrix: &Transform3D<f64>) -> Affine {
    let w = matrix.m44;
    if w.is_nan() || w <= 0.0 {
        return COLLAPSED;
    }
    let (e, f) = (matrix.m41 / w, matrix.m42 / w);
    let fit = [
        (matrix.m11 - e * matrix.m14) / w,
        (matrix.m12 - f * matrix.m14) / w,
        (matrix.m21 - e * matrix.m24) / w,
        (matrix.m22 - f * matrix.m24) / w,
        e,
        f,
    ];
    if !fit.iter().all(|v| v.is_finite()) {
        return COLLAPSED;
    }
    // Painters work in f32, and unbounded values overflow the hit test's determinant
    let max = f32::MAX as f64;
    let affine = Affine::new(fit.map(|v| v.clamp(-max, max)));
    // An edge-on 3D rotation leaves rounding noise where a zero belongs
    if !matrix.is_2d() && affine.determinant().abs() < 1e-12 {
        COLLAPSED
    } else {
        affine
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attribute, BaseDocument, DocumentConfig, NodeId};
    use kurbo::Point;
    use markup5ever::{LocalName, QualName, ns};

    fn name(local: &str) -> QualName {
        QualName::new(None, ns!(html), LocalName::from(local))
    }

    fn block(doc: &mut BaseDocument, style: &str) -> NodeId {
        let attrs = vec![Attribute {
            name: name("style"),
            value: format!("display:block;{style}"),
        }];
        doc.mutate().create_element(name("div"), attrs)
    }

    /// A 100px box at (100, 100) holding a child that fills it, resolved once.
    fn resolved(style: &str) -> (BaseDocument, NodeId, NodeId) {
        let mut doc = BaseDocument::new(DocumentConfig::default());
        let html = block(&mut doc, "");
        let body = block(&mut doc, "margin:0;padding:100px;");
        let boxed = block(&mut doc, &format!("width:100px;height:100px;{style}"));
        let child = block(&mut doc, "width:100px;height:100px;");
        {
            let mut m = doc.mutate();
            let root = m.doc.root_node().id;
            m.append_children(root, &[html]);
            m.append_children(html, &[body]);
            m.append_children(body, &[boxed]);
            m.append_children(boxed, &[child]);
        }
        doc.resolve(0.0);
        (doc, boxed, child)
    }

    fn affine(style: &str) -> Affine {
        let (doc, boxed, _) = resolved(style);
        doc.nodes[boxed].transform().unwrap_or(Affine::IDENTITY)
    }

    fn assert_close(actual: Affine, expected: Affine) {
        let pairs = actual.as_coeffs().into_iter().zip(expected.as_coeffs());
        for (a, e) in pairs {
            assert!((a - e).abs() < 1e-4, "{actual:?} != {expected:?}");
        }
    }

    fn hits_box(doc: &BaseDocument, boxed: NodeId, child: NodeId) -> bool {
        // The centre, which a collapsed box maps onto, and a point beside it
        [(150.0, 150.0), (120.0, 130.0)].into_iter().any(|(x, y)| {
            doc.hit(x, y)
                .is_some_and(|hit| hit.node_id == boxed || hit.node_id == child)
        })
    }

    /// CSS order is `translate`, `rotate`, `scale`, then the `transform` list, so a
    /// later rotation must not swing an earlier translation around.
    #[test]
    fn individual_properties_compose_before_the_transform_list() {
        let actual = affine(
            "transform-origin:0 0;translate:10px 20px;rotate:90deg;scale:2 3;\
             transform:translate(5px,7px);",
        );
        let expected = Affine::translate((10.0, 20.0))
            * Affine::rotate(std::f64::consts::FRAC_PI_2)
            * Affine::scale_non_uniform(2.0, 3.0)
            * Affine::translate((5.0, 7.0));
        assert_close(actual, expected);
    }

    #[test]
    fn a_2d_transform_list_keeps_its_affine_about_the_origin() {
        let actual = affine("transform:translate(5px,6px) rotate(30deg) scale(2,3);");
        let origin = Affine::translate((50.0, 50.0));
        let list = Affine::translate((5.0, 6.0))
            * Affine::rotate(std::f64::consts::FRAC_PI_6)
            * Affine::scale_non_uniform(2.0, 3.0);
        assert_close(actual, origin * list * origin.inverse());
    }

    #[test]
    fn a_3d_rotation_narrows_the_box() {
        let cos = std::f64::consts::FRAC_1_SQRT_2;
        for style in [
            "transform:rotateY(45deg);",
            "rotate:y 45deg;",
            "rotate:0 1 0 45deg;",
        ] {
            let expected = Affine::new([cos, 0.0, 0.0, 1.0, 50.0 * (1.0 - cos), 0.0]);
            assert_close(affine(style), expected);
        }
    }

    #[test]
    fn a_z_translation_under_perspective_scales_about_the_origin() {
        let origin = Affine::translate((50.0, 50.0));
        for (style, scale) in [
            ("transform:perspective(200px) translateZ(100px);", 2.0),
            // The origin's depth puts the element's plane 100px behind the perspective origin
            (
                "transform:perspective(200px);transform-origin:50% 50% 100px;",
                1.0 / 1.5,
            ),
        ] {
            let expected = origin * Affine::scale(scale) * origin.inverse();
            assert_close(affine(style), expected);
        }
    }

    #[test]
    fn a_degenerate_matrix_collapses_the_box_and_takes_no_hit() {
        let (doc, boxed, child) = resolved("");
        assert!(hits_box(&doc, boxed, child), "control");

        for style in [
            "transform:scale(0);",
            "transform:matrix(0,0,0,0,0,0);",
            "transform:matrix3d(0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0);",
            "transform:rotateY(90deg);",
            "rotate:x 90deg;",
            // w is 0, then negative: the origin is at or behind the viewer
            "transform:perspective(0) translateZ(1px);",
            "transform:perspective(100px) translateZ(200px);",
        ] {
            let (doc, boxed, child) = resolved(style);
            let t = doc.nodes[boxed].transform().expect(style);
            assert_eq!(t.determinant(), 0.0, "{style} {t:?}");
            assert!(t.is_finite(), "{style} {t:?}");
            assert_eq!(t * Point::new(0.0, 0.0), Point::new(50.0, 50.0), "{style}");
            assert!(!hits_box(&doc, boxed, child), "{style}");
        }
    }

    /// `perspective(0)` is read as 1px, which leaves the element's own plane in place.
    #[test]
    fn perspective_zero_still_paints() {
        assert_close(affine("transform:perspective(0);"), Affine::IDENTITY);
        let (doc, boxed, _) = resolved("transform:perspective(0) rotateY(45deg);");
        let t = doc.nodes[boxed].transform().expect("a transform");
        assert!(t.is_finite() && t.determinant() > 0.0, "{t:?}");
    }

    #[test]
    fn huge_values_stay_finite_through_layout_and_hit_testing() {
        for style in [
            "transform:scale(1e38) scale(1e38) scale(1e38);",
            "transform:scale(1e38) scale(1e38) scale(1e38) scale(1e38) scale(1e38) \
             scale(1e38) scale(1e38) scale(1e38) scale(1e38);",
            "translate:1e39px 1e39px 1e39px;scale:1e39;",
            "transform:perspective(1e39px) translateZ(1e39px) rotateX(45deg);",
            "transform:translateX(1e39px);transform-origin:1e39px 1e39px 1e39px;",
        ] {
            let (doc, boxed, child) = resolved(style);
            let t = doc.nodes[boxed].transform().unwrap_or(Affine::IDENTITY);
            assert!(t.is_finite(), "{style} {t:?}");
            hits_box(&doc, boxed, child);
        }
    }
}
