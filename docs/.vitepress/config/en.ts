import { type LocaleConfig } from './types';

export const en: LocaleConfig = {
    lang: 'en-US',
    label: 'English',
    description: 'A low-latency WebRTC platform for audio, video and data — SFU core with a two-way RTP/RTSP gateway',

    themeConfig: {
        nav: [
            { text: 'Home', link: '/' },
            { text: 'Guide', link: '/guide/what-is-live777' }
        ],

        sidebar: {
            '/guide/': {
                base: '/guide/',
                items: [
                    {
                        text: 'Introduction',
                        collapsed: false,
                        items: [
                            { text: 'What is live777 ?', link: 'what-is-live777' },
                            { text: 'Installation', link: 'installation' },
                            { text: 'Getting Started', link: 'getting-started' },
                            { text: 'For developer', link: 'developer' },
                        ]
                    },
                    {
                        text: 'Components',
                        collapsed: false,
                        items: [
                            { text: 'Live777', link: 'live777' },
                            { text: 'livehal', link: 'livehal' },
                            { text: 'Cable', link: 'cable' },
                            { text: 'Wayland Source', link: 'wayland' },
                            { text: 'Web UI', link: 'webui' },
                            { text: 'Recorder', link: 'recorder' },
                            { text: 'LiveMan', link: 'liveman' },
                            { text: 'WhipInto', link: 'whipinto' },
                            { text: 'WhepFrom', link: 'whepfrom' },
                            { text: 'WhipSynth', link: 'whipsynth' },
                            { text: 'WhepProbe', link: 'whepprobe' },
                            { text: 'WhepWright', link: 'whepwright' },
                            { text: 'LiveWrk', link: 'livewrk' },
                            { text: 'NET4MQTT', link: 'net4mqtt' },
                            { text: 'Troubleshooting', link: 'troubleshooting' },
                        ]
                    },
                    {
                        text: 'Example',
                        collapsed: false,
                        items: [
                            { text: 'Raspberry Pi', link: 'raspberry-pi' },
                            { text: 'OBS Studio', link: 'obs-studio' },
                            { text: 'FFmpeg', link: 'ffmpeg' },
                            { text: 'Gstreamer', link: 'gstreamer' },
                            { text: 'VLC', link: 'vlc' },
                            { text: 'Unitree Go2', link: 'unitree' },
                        ]
                    },
                    {
                        text: 'Reference',
                        collapsed: false,
                        items: [
                            { text: 'Live777 API', link: 'live777-api' },
                            { text: 'LiveMan API', link: 'liveman-api' },
                            { text: 'Monitoring', link: 'monitoring' },
                            { text: 'Resource Usage', link: '/usage' },
                        ]
                    }
                ]
            },
        },
    }
};
