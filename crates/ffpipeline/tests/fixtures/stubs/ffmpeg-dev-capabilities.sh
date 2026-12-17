#!/bin/sh
case "$1 $2" in
  '-version '*) echo 'ffmpeg version n9.1-etv.dev.deadbeef Copyright' ;;
  '-hide_banner -etv_capabilities') echo '{"schema_version":1,"capabilities":["paced_input_handles_sparse_subtitles","shortest_schedules_separate_inputs","qsv_decode_reliable","qsv_fixed_pool_d3d11_reliable","vaapi_hevc_surface_alignment","vaapi_libplacebo_tonemap_safe","skipped_picture_captions_reliable","videotoolbox_caption_sei_reliable","videotoolbox_hw_decode_fallback_reliable","amf_decode_reliable","amf_vpp_reliable","amf_hevc_metadata_reliable","cuda_pad_extended_formats","hw_overlay_honors_visible_size","vulkan_temporal_filter_lock_safe","scale_vulkan_honors_frame_size","rkmpp_forced_idr_exact","rkmpp_nv15_swscale_safe","shortest_video_early_release"]}' ;;
esac
exit 0
